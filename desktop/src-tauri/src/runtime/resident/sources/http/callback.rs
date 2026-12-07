//! Terminal-result delivery for prompts admitted over the local HTTP API.
//!
//! A callback is a report about a *settled* prompt. It never participates in
//! settlement: the pass thread writes the terminal queue row and walks away, and
//! this module reads that row on the supervisor tick and posts the report on its
//! own worker thread. A slow or unreachable callback target therefore cannot
//! delay, fail or alter a pass.
//!
//! Every terminal status is reported — `completed`, `failed`, `cancelled`,
//! `superseded` and `dropped` — whenever the row carries a callback URL. A
//! superseded or dropped prompt never ran, so its report carries neither result
//! nor error.
//!
//! Delivery policy: one attempt immediately, then at 1 s, 5 s, 30 s, 2 min and
//! 10 min, each with a short timeout. A 2xx is success, a 4xx is final (no
//! retry), and anything else is retried. Failures are logged; the prompt row is
//! never touched.
//!
//! Transport: a plain HTTP/1.1 POST over `std::net::TcpStream`. v1 delivers
//! `http://` callback URLs only; an `https://` URL is accepted at admission but
//! reported as unserviceable, because adding a TLS client stack for one
//! loopback-era feature is not justified here.

use std::{
    io::{Read, Write},
    net::{TcpStream, ToSocketAddrs},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread,
    time::Duration,
};

use aworkit_local_store::QueueItem;
use serde_json::{Value, json};

use super::super::super::super::service::DesktopRuntime;
use super::model::status_name;

/// Seconds to wait before each delivery attempt, in order.
const RETRY_DELAYS_SECONDS: [u64; 6] = [0, 1, 5, 30, 120, 600];
/// How long one delivery attempt may take, end to end.
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(3);
/// How much of a callback target's answer is read before the socket is closed.
const MAX_RESPONSE_BYTES: u64 = 8 * 1024;
/// How often the worker re-checks its stop flag while idle.
const IDLE_POLL: Duration = Duration::from_millis(100);

/// One terminal prompt, resolved into everything the report needs.
#[derive(Clone, Debug)]
pub(crate) struct CallbackJob {
    url: String,
    prompt_id: String,
    resident_id: String,
    status: String,
    result: Option<String>,
    error: Option<String>,
    started_at: Option<i64>,
    finished_at: Option<i64>,
}

impl CallbackJob {
    /// Builds the report of one settled row, or `None` when it wants none.
    pub(crate) fn from_item(item: &QueueItem) -> Option<Self> {
        let url = item.callback_url.clone()?;
        Some(Self {
            url,
            prompt_id: item
                .prompt_id
                .clone()
                .unwrap_or_else(|| item.item_id.clone()),
            resident_id: item.chat_id.clone(),
            status: status_name(item),
            result: item.result_text.clone(),
            error: item.error.clone(),
            started_at: item.started_at_epoch_ms,
            finished_at: item.finished_at_epoch_ms,
        })
    }

    /// The posted body. Never contains a credential or an absolute host path:
    /// it is a report about one prompt, nothing else.
    fn body(&self) -> Value {
        json!({
            "promptId": self.prompt_id,
            "residentId": self.resident_id,
            "status": self.status,
            "result": self.result,
            "error": self.error,
            "startedAt": self.started_at,
            "finishedAt": self.finished_at,
        })
    }
}

/// The single delivery worker.
///
/// One thread serves every callback of the process, so a burst of settlements
/// cannot spawn an unbounded number of threads. Dropping the dispatcher stops
/// and joins it: no callback thread outlives the runtime that owns it.
pub(crate) struct CallbackDispatcher {
    sender: Sender<CallbackJob>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl CallbackDispatcher {
    pub(crate) fn start() -> Result<Self, String> {
        let (sender, receiver) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let worker = thread::Builder::new()
            .name("aworkit-resident-callbacks".into())
            .spawn(move || worker_loop(receiver, worker_stop))
            .map_err(|error| format!("the Resident callback thread could not start: {error}"))?;
        Ok(Self {
            sender,
            stop,
            worker: Some(worker),
        })
    }

    /// A handle that can queue one report without borrowing the dispatcher.
    ///
    /// The registry needs this because it holds one lock over both the worker
    /// and the set of already-reported prompts.
    pub(crate) fn sender(&self) -> Sender<CallbackJob> {
        self.sender.clone()
    }
}

impl Drop for CallbackDispatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            if worker.join().is_err() {
                eprintln!("aworkit: the Resident callback thread panicked");
            }
        }
    }
}

fn worker_loop(receiver: Receiver<CallbackJob>, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::SeqCst) {
        match receiver.recv_timeout(IDLE_POLL) {
            Ok(job) => deliver(&job, &stop),
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// Delivers one report, following the documented retry schedule.
fn deliver(job: &CallbackJob, stop: &AtomicBool) {
    let body = job.body().to_string();
    for (attempt, delay) in RETRY_DELAYS_SECONDS.iter().enumerate() {
        if !sleep_unless_stopped(stop, Duration::from_secs(*delay)) {
            return;
        }
        match post_json(&job.url, &body) {
            Ok(status) if (200..300).contains(&status) => return,
            Ok(status) if (400..500).contains(&status) => {
                // The caller's endpoint rejected the report: retrying the same
                // body would only repeat the rejection.
                eprintln!(
                    "aworkit: Resident callback for prompt '{}' was rejected with HTTP {status}",
                    job.prompt_id
                );
                return;
            }
            Ok(status) => {
                eprintln!(
                    "aworkit: Resident callback for prompt '{}' answered HTTP {status} on attempt {}",
                    job.prompt_id,
                    attempt + 1
                );
            }
            Err(error) => {
                if !error.retryable {
                    eprintln!(
                        "aworkit: Resident callback for prompt '{}' cannot be delivered: {}",
                        job.prompt_id, error.message
                    );
                    return;
                }
                eprintln!(
                    "aworkit: Resident callback for prompt '{}' failed on attempt {}: {}",
                    job.prompt_id,
                    attempt + 1,
                    error.message
                );
            }
        }
    }
    eprintln!(
        "aworkit: Resident callback for prompt '{}' was abandoned after {} attempts",
        job.prompt_id,
        RETRY_DELAYS_SECONDS.len()
    );
}

/// Sleeps in short slices so a shutdown never waits for a retry delay.
fn sleep_unless_stopped(stop: &AtomicBool, total: Duration) -> bool {
    let mut slept = Duration::ZERO;
    while slept < total {
        if stop.load(Ordering::SeqCst) {
            return false;
        }
        thread::sleep(IDLE_POLL.min(total - slept));
        slept += IDLE_POLL;
    }
    !stop.load(Ordering::SeqCst)
}

/// Why one attempt failed, and whether another attempt could help.
struct DeliveryError {
    message: String,
    retryable: bool,
}

impl DeliveryError {
    fn retryable(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: true,
        }
    }

    fn permanent(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: false,
        }
    }
}

/// Posts one JSON body to one `http://` URL and returns the status code.
fn post_json(url: &str, body: &str) -> Result<u16, DeliveryError> {
    let parsed = url::Url::parse(url)
        .map_err(|error| DeliveryError::permanent(format!("the URL is not valid: {error}")))?;
    if parsed.scheme() != "http" {
        return Err(DeliveryError::permanent(format!(
            "only http:// callback URLs are delivered in v1, not {}://",
            parsed.scheme()
        )));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| DeliveryError::permanent("the URL names no host"))?;
    let port = parsed
        .port_or_known_default()
        .ok_or_else(|| DeliveryError::permanent("the URL names no port"))?;
    let address = (host, port)
        .to_socket_addrs()
        .map_err(|error| DeliveryError::retryable(format!("the host does not resolve: {error}")))?
        .next()
        .ok_or_else(|| DeliveryError::retryable("the host resolves to no address"))?;
    let mut stream = TcpStream::connect_timeout(&address, ATTEMPT_TIMEOUT)
        .map_err(|error| DeliveryError::retryable(format!("connect failed: {error}")))?;
    let _ = stream.set_read_timeout(Some(ATTEMPT_TIMEOUT));
    let _ = stream.set_write_timeout(Some(ATTEMPT_TIMEOUT));

    let path = if parsed.path().is_empty() {
        "/"
    } else {
        parsed.path()
    };
    let target = match parsed.query() {
        Some(query) => format!("{path}?{query}"),
        None => path.to_owned(),
    };
    let host_header = match parsed.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    };
    let request = format!(
        "POST {target} HTTP/1.1\r\n\
         Host: {host_header}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|error| DeliveryError::retryable(format!("write failed: {error}")))?;
    stream
        .flush()
        .map_err(|error| DeliveryError::retryable(format!("write failed: {error}")))?;

    let mut response = Vec::new();
    if let Err(error) = (&mut stream)
        .take(MAX_RESPONSE_BYTES)
        .read_to_end(&mut response)
    {
        // A target that closes without answering still told us nothing about
        // its verdict, so the attempt counts as failed.
        return Err(DeliveryError::retryable(format!(
            "the answer could not be read: {error}"
        )));
    }
    parse_status(&response)
        .ok_or_else(|| DeliveryError::retryable("the answer was not an HTTP/1.x response"))
}

/// The status code of one HTTP/1.x response head.
fn parse_status(response: &[u8]) -> Option<u16> {
    let head = response.split(|byte| *byte == b'\n').next()?;
    let line = std::str::from_utf8(head).ok()?;
    let mut parts = line.split_whitespace();
    let version = parts.next()?;
    if !version.starts_with("HTTP/1.") {
        return None;
    }
    parts.next()?.parse::<u16>().ok()
}

/// Queues a report for every settled prompt that has not had one yet.
///
/// This is a read-only scan of the terminal rows the store retains; the caller
/// owns the tick. A row is reported once per process: the in-memory dispatch set
/// remembers it, and the set is trimmed to the rows that still exist, so it
/// cannot grow without bound.
pub(crate) fn dispatch_pending(runtime: &Arc<Mutex<DesktopRuntime>>) {
    let (store, chat_ids) = match runtime.lock() {
        Ok(core) => match core.residents.list_residents() {
            Ok(records) => (
                core.residents.clone(),
                records
                    .into_iter()
                    .map(|record| record.chat_id)
                    .collect::<Vec<_>>(),
            ),
            Err(error) => {
                eprintln!("aworkit: could not list Residents for callbacks: {error}");
                return;
            }
        },
        Err(_) => {
            eprintln!("aworkit: cannot dispatch Resident callbacks without the runtime lock");
            return;
        }
    };

    let mut seen = std::collections::HashSet::new();
    let mut jobs = Vec::new();
    for chat_id in &chat_ids {
        let items = match store.terminal_with_callback(
            chat_id,
            super::super::super::types::RESIDENT_BRANCH_ID,
            super::RETAINED_TERMINAL_PROMPTS,
        ) {
            Ok(items) => items,
            Err(error) => {
                eprintln!("aworkit: could not read settled Resident prompts: {error}");
                continue;
            }
        };
        for item in items {
            seen.insert(item.item_id.clone());
            if let Some(job) = CallbackJob::from_item(&item) {
                jobs.push((item.item_id, job));
            }
        }
    }

    let Ok(core) = runtime.lock() else {
        eprintln!("aworkit: cannot dispatch Resident callbacks without the runtime lock");
        return;
    };
    for (item_id, job) in jobs {
        core.http.enqueue_callback(&item_id, job);
    }
    core.http.retain_callbacks(&seen);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_response_status_line_is_read_and_anything_else_is_refused() {
        assert_eq!(parse_status(b"HTTP/1.1 204 No Content\r\n\r\n"), Some(204));
        assert_eq!(parse_status(b"HTTP/1.0 202 Accepted\r\n"), Some(202));
        assert_eq!(parse_status(b"ICY 200 OK\r\n"), None);
        assert_eq!(parse_status(b"HTTP/1.1 abc\r\n"), None);
        assert_eq!(parse_status(b""), None);
    }
}
