//! Native registry tests exercise ownership, recovery, final collection and Stop.
use super::{registry::JobRegistry, *};
use aworkit_capability_host::ProcessSpecV1;
use std::time::Instant;

#[test]
fn python_jobs_validate_code_and_require_every_frozen_control() {
    assert!(
        validate(
            "python_start",
            &json!({"script":"print(1)","interactive":true})
        )
        .is_ok()
    );
    for args in [
        json!({"command":"print(1)"}),
        json!({"script":""}),
        json!({"script":"x\u{0000}"}),
        json!({"script":"x".repeat(262145)}),
        json!({"script":"print(1)","interactive":"true"}),
        json!({"script":"print(1)","interpreter":"unauthorized.exe"}),
    ] {
        assert!(validate("python_start", &args).is_err(), "{args}");
    }
    let bindings = freeze_file_tool_bindings(
        &IDS.iter()
            .map(|id| WorkflowToolBindingV1 {
                capability_id: (*id).into(),
                configuration: json!({}),
                credential_bindings: Vec::new(),
                definition: None,
                options: Default::default(),
            })
            .collect::<Vec<_>>(),
    )
    .unwrap();
    assert!(controls_available(&bindings));
    for missing in [OUTPUT, INPUT, STOP, LIST] {
        let partial = bindings
            .iter()
            .filter(|b| b.capability_id != missing)
            .cloned()
            .collect::<Vec<_>>();
        assert!(!controls_available(&partial));
    }
    // Launch and retention are optional for ordinary Python to yield safely.
    let controls = bindings
        .into_iter()
        .filter(|b| [OUTPUT, INPUT, STOP, LIST].contains(&b.capability_id.as_str()))
        .collect::<Vec<_>>();
    assert!(controls_available(&controls));
}

fn spec(command: &str) -> ProcessSpecV1 {
    BuiltInProcessTools::<NativeProcessPort>::shell_spec(&ShellInvocationV1 {
        mode: ToolAuthorityModeV1::HostShell,
        shell_program: shell_program().unwrap(),
        command_text: command.into(),
        working_directory: None,
        environment: BTreeMap::new(),
        limits: HostToolLimitsV1::default(),
    })
    .unwrap()
}
fn long_command() -> &'static str {
    #[cfg(windows)]
    {
        "powershell -NoProfile -NonInteractive -Command Start-Sleep -Seconds 20"
    }
    #[cfg(not(windows))]
    {
        "sleep 20"
    }
}

#[test]
fn subagent_jobs_isolate_siblings_but_remain_owned_and_cancelled_by_the_chat() {
    let root = tempfile::tempdir().unwrap();
    let jobs = JobRegistry::open(root.path().join("jobs")).unwrap();
    let cancellation = CancellationToken::default();
    let a = jobs
        .start_scoped(
            "chat",
            "launch.a",
            Some("child.a"),
            &spec(long_command()),
            true,
            cancellation.clone(),
        )
        .unwrap();
    let b = jobs
        .start_scoped(
            "chat",
            "launch.b",
            Some("child.b"),
            &spec(long_command()),
            true,
            cancellation.clone(),
        )
        .unwrap();
    assert_eq!(
        jobs.list_scoped("chat", Some("child.a")).unwrap()["jobs"][0]["jobId"],
        a
    );
    assert_eq!(
        jobs.list_scoped("chat", None).unwrap()["jobs"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    for operation in ["job_output", "job_input", "job_stop", "job_keep"] {
        assert!(
            jobs.control_scoped(
                "chat",
                Some("child.a"),
                operation,
                &json!({"jobId":b,"text":"x","reason":"x"}),
                &cancellation
            )
            .is_err()
        );
    }
    let notice = jobs
        .completion_notice_scoped("chat", Some("child.a"))
        .unwrap()
        .unwrap();
    assert!(notice.contains(&a));
    assert!(!notice.contains(&b));
    jobs.stop_unkept_scoped("chat", Some("child.a"));
    wait_terminal(&jobs, "chat", &a);
    assert!(
        jobs.completion_notice_scoped("chat", Some("child.a"))
            .unwrap()
            .is_none()
    );
    assert!(jobs.completion_notice("chat").unwrap().is_some());
    assert_eq!(
        jobs.output("chat", &b, None, 4096, Duration::ZERO, &cancellation)
            .unwrap()["running"],
        true
    );
    cancellation.cancel();
    wait_terminal(&jobs, "chat", &b);
    assert!(jobs.completion_notice("chat").unwrap().is_none());
}
fn wait_terminal(jobs: &JobRegistry, owner: &str, id: &str) -> Value {
    let start = Instant::now();
    loop {
        let out = jobs
            .output(
                owner,
                id,
                None,
                65536,
                Duration::from_millis(100),
                &CancellationToken::default(),
            )
            .unwrap();
        jobs.acknowledge(owner, &out).unwrap();
        if out["running"] == false {
            return out;
        }
        assert!(start.elapsed() < Duration::from_secs(5), "{out}");
    }
}

#[test]
fn jobs_enforce_owner_deduplicate_start_and_require_collection() {
    let root = tempfile::tempdir().unwrap();
    let jobs = JobRegistry::open(root.path().join("jobs")).unwrap();
    let id = jobs
        .start(
            "chat.a",
            "invocation.one",
            &spec(long_command()),
            false,
            CancellationToken::default(),
        )
        .unwrap();
    assert_eq!(
        id,
        jobs.start(
            "chat.a",
            "invocation.one",
            &spec("echo forbidden-replay"),
            false,
            CancellationToken::default()
        )
        .unwrap()
    );
    assert!(
        jobs.output(
            "chat.b",
            &id,
            None,
            4096,
            Duration::ZERO,
            &CancellationToken::default()
        )
        .is_err()
    );
    for op in ["job_stop", "job_keep", "job_input"] {
        assert!(
            jobs.control(
                "chat.b",
                op,
                &json!({"jobId":id,"text":"x","reason":"x"}),
                &CancellationToken::default()
            )
            .is_err()
        );
    }
    assert!(jobs.completion_notice("chat.a").unwrap().is_some());
    assert!(jobs.completion_notice("chat.b").unwrap().is_none());
    let out = jobs
        .control(
            "chat.a",
            "job_stop",
            &json!({"jobId":id}),
            &CancellationToken::default(),
        )
        .unwrap();
    assert!(
        jobs.completion_notice("chat.a").unwrap().is_some(),
        "uncommitted output must remain outstanding"
    );
    jobs.acknowledge("chat.a", &out).unwrap();
    assert_eq!(out["treeEmpty"], true, "{out}");
    assert!(jobs.completion_notice("chat.a").unwrap().is_none());
}

#[test]
fn explicit_retention_and_next_turn_stop_are_observed() {
    let root = tempfile::tempdir().unwrap();
    let jobs = JobRegistry::open(root.path().join("jobs")).unwrap();
    let id = jobs
        .start(
            "chat.a",
            "one",
            &spec(long_command()),
            false,
            CancellationToken::default(),
        )
        .unwrap();
    jobs.control(
        "chat.a",
        "job_keep",
        &json!({"jobId":id,"reason":"User needs the development server"}),
        &CancellationToken::default(),
    )
    .unwrap();
    assert!(jobs.completion_notice("chat.a").unwrap().is_none());
    let next_pass = CancellationToken::default();
    jobs.attach("chat.a", next_pass.clone());
    next_pass.cancel();
    let result = wait_terminal(&jobs, "chat.a", &id);
    assert_eq!(result["treeEmpty"], true, "{result}");
    assert_eq!(result["status"], "stopped");
}

#[test]
fn reopened_registry_never_replays_and_keeps_output_cursor() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("jobs");
    let jobs = JobRegistry::open(path.clone()).unwrap();
    let id = jobs
        .start(
            "chat.a",
            "completed",
            &spec("echo durable-output"),
            false,
            CancellationToken::default(),
        )
        .unwrap();
    let out = wait_terminal(&jobs, "chat.a", &id);
    assert_eq!(out["exitCode"], 0);
    let running = jobs
        .start(
            "chat.a",
            "uncertain",
            &spec(long_command()),
            false,
            CancellationToken::default(),
        )
        .unwrap();
    drop(jobs);
    std::thread::sleep(Duration::from_millis(300));
    let jobs = JobRegistry::open(path).unwrap();
    let reread = jobs
        .output(
            "chat.a",
            &id,
            None,
            4096,
            Duration::ZERO,
            &CancellationToken::default(),
        )
        .unwrap();
    assert_eq!(reread["stdout"], "");
    assert_eq!(
        running,
        jobs.start(
            "chat.a",
            "uncertain",
            &spec("echo must-not-run"),
            false,
            CancellationToken::default()
        )
        .unwrap()
    );
    let interrupted = jobs
        .output(
            "chat.a",
            &running,
            None,
            4096,
            Duration::ZERO,
            &CancellationToken::default(),
        )
        .unwrap();
    assert_eq!(interrupted["status"], "interrupted");
    assert_eq!(interrupted["running"], false);
}

#[test]
fn restart_recovers_output_written_after_the_last_lifecycle_snapshot() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("jobs");
    let jobs = JobRegistry::open(path.clone()).unwrap();
    let id = jobs
        .start(
            "chat.a",
            "crash-output",
            &spec(long_command()),
            false,
            CancellationToken::default(),
        )
        .unwrap();
    // Emulate output flushed immediately before the host goes away. The
    // persisted start snapshot still reports zero bytes.
    std::fs::write(path.join(&id).join("stdout.log"), vec![b'x'; 100_000]).unwrap();
    drop(jobs);
    std::thread::sleep(Duration::from_millis(300));
    let jobs = JobRegistry::open(path).unwrap();
    let out = jobs
        .output(
            "chat.a",
            &id,
            None,
            4096,
            Duration::ZERO,
            &CancellationToken::default(),
        )
        .unwrap();
    assert_eq!(out["stdout"].as_str().unwrap().len(), 4096);
    assert_eq!(out["moreOutput"], true);
    jobs.acknowledge("chat.a", &out).unwrap();
    assert!(jobs.completion_notice("chat.a").unwrap().is_some());
}

/// A rejected job call must name the argument it rejected, because the caller
/// cannot inspect the contract and otherwise only guesses and retries.
#[test]
fn job_argument_rejections_name_the_offending_key() {
    let cases = [
        (
            json!({"jobId":"job.a","maxBytes":4096}),
            "does not accept the argument 'maxBytes'",
            "jobId, cursor, waitMs, maximumBytes",
        ),
        (json!({"cursor":{}}), "requires the argument 'jobId'", ""),
        (
            json!({"jobId":"job.a","waitMs":90000}),
            "argument 'waitMs' must be an integer between 0 and 60000",
            "",
        ),
        (
            json!({"jobId":"job.a","cursor":{"stdout":0}}),
            "cursor must be an object with exactly the byte offsets",
            "",
        ),
    ];
    for (args, expected, accepted) in cases {
        let error = validate("job_output", &args).expect_err(&format!("{args}"));
        let text = error.to_string();
        assert!(text.contains(expected), "{args}: {text}");
        if !accepted.is_empty() {
            assert!(text.contains(accepted), "{args}: {text}");
        }
    }
    let unknown = validate("job_teleport", &json!({})).expect_err("unknown operation");
    assert!(
        unknown
            .to_string()
            .contains("supported operations are shell_start"),
        "{unknown}"
    );
}

#[test]
fn job_release_and_tail_mode_are_validated() {
    // Every accepted shape is cheap; every rejected shape names what it refused.
    assert!(validate("job_release", &json!({"jobId":"job.a"})).is_ok());
    assert!(
        validate(
            "job_release",
            &json!({"jobId":"job.a","reason":"log not needed","discardOutput":true})
        )
        .is_ok()
    );
    assert!(
        validate(
            "job_release",
            &json!({"jobId":"job.a","discardOutput":"yes"})
        )
        .is_err()
    );
    assert!(validate("job_release", &json!({"jobId":"job.a","discard":true})).is_err());
    assert!(validate("job_output", &json!({"jobId":"job.a","mode":"tail"})).is_ok());
    assert!(validate("job_output", &json!({"jobId":"job.a","mode":"read"})).is_ok());
    assert!(validate("job_output", &json!({"jobId":"job.a","mode":"sideways"})).is_err());
}

/// A thousand unresolved jobs must not produce a notice that grows with them. The
/// dispatch bound is 4 KiB, so the notice summarizes and states what it omitted;
/// no job count may fail a request or end a turn.
#[test]
fn the_completion_notice_is_bounded_and_states_what_it_omitted() {
    let inventory: Vec<String> = (0..1000)
        .map(|index| format!("job.{index:064x}: finished; output not collected"))
        .collect();
    let notice = super::registry::render_job_notice(&inventory);
    assert!(
        notice.len() <= aworkit_capability_host::MAX_RETRY_NOTICE_BYTES,
        "the notice is bounded: {} bytes",
        notice.len()
    );
    assert!(notice.starts_with("Before finishing this response"));
    assert!(
        notice.contains("more unresolved job(s) are not listed"),
        "the omitted count is stated: {notice}"
    );
    assert!(
        notice.contains("job_list"),
        "the notice says how to retrieve the rest"
    );

    // A small inventory is listed in full, with no omission sentence.
    let small = vec!["job.aa: still running".to_string()];
    let notice = super::registry::render_job_notice(&small);
    assert!(notice.contains("job.aa: still running"));
    assert!(!notice.contains("are not listed"));
}
