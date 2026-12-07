import { describe, expect, it } from "vitest";
import {
  apiSource,
  emptyResidentDraft,
  formatResidentCost,
  formatResidentDuration,
  formatResidentTime,
  formatCountdown,
  humanInterval,
  intervalConfig,
  largestScheduleUnit,
  MAX_RESIDENT_PROMPT_BYTES,
  nextResidentRun,
  RESIDENT_SUPERSEDED_REASON,
  residentBadge,
  residentBudgetProgress,
  residentComposerGate,
  residentControlAvailability,
  residentLastPassLabel,
  residentNoticeState,
  residentRestartAvailability,
  residentRowHint,
  residentRunCue,
  residentScheduleLabel,
  residentSettingsDraft,
  residentSourceDetail,
  residentSourceSummary,
  residentStartNowAvailability,
  residentTransitionNotice,
  sourceDraftFor,
  validateResidentDraft,
  validateResidentSettings,
  validateSourceDraft,
  watchConfig,
  type ResidentDraft,
} from "./resident";
import {
  residentSnapshot,
  residentSource,
  residentSummary,
} from "../test/fixtures/resident";

describe("residentBadge", () => {
  it("maps every lifecycle state to its one badge", () => {
    expect(residentBadge("idle", null, 0)).toEqual({
      tone: "idle",
      label: "Idle",
      outline: false,
    });
    expect(residentBadge("running", null, 0)).toEqual({
      tone: "running",
      label: "Running",
      outline: false,
    });
    expect(residentBadge("idle", null, 2)).toEqual({
      tone: "queued",
      label: "Queued",
      outline: true,
    });
    expect(residentBadge("paused", "user", 0)).toEqual({
      tone: "paused",
      label: "Paused",
      outline: false,
    });
    expect(residentBadge("paused", "budget", 0)).toEqual({
      tone: "budget",
      label: "Budget",
      outline: false,
    });
    for (const reason of [
      "provider_failure",
      "configuration",
      "dependency",
      "interrupted",
    ] as const) {
      expect(residentBadge("paused", reason, 0).tone).toBe("failure");
    }
    expect(residentBadge("completed", null, 3)).toEqual({
      tone: "completed",
      label: "Completed",
      outline: false,
    });
    // A Restart is terminal but neutral: the old Run is history, not a failure.
    expect(residentBadge("superseded", null, 2)).toEqual({
      tone: "superseded",
      label: "Restarted",
      outline: false,
    });
  });

  it("reads the compact sidebar summary through the same mapping", () => {
    expect(
      residentBadge(
        residentSummary({ state: "paused", pauseReason: "budget" }).state,
        residentSummary({ state: "paused", pauseReason: "budget" }).pauseReason,
        0,
      ),
    ).toEqual(residentBadge("paused", "budget", 0));
  });
});

describe("residentRowHint", () => {
  const now = new Date(2026, 11, 6, 9, 0).getTime();

  it("says what happens next", () => {
    expect(
      residentRowHint(
        residentSummary({ nextDueAtEpochMs: new Date(2026, 11, 6, 14, 5).getTime() }),
        now,
      ),
    ).toBe("Next 14:05");
    expect(residentRowHint(residentSummary({ queueDepth: 2 }), now)).toBe(
      "2 queued",
    );
    expect(
      residentRowHint(
        residentSummary({ state: "paused", pauseReason: "budget" }),
        now,
      ),
    ).toBe("Paused · budget");
    expect(
      residentRowHint(residentSummary({ state: "paused", pauseReason: "user" }), now),
    ).toBe("Paused");
    expect(residentRowHint(residentSummary({ state: "completed" }), now)).toBe(
      "Completed",
    );
    expect(residentRowHint(residentSummary({ state: "running" }), now)).toBe(
      "Pass running",
    );
    // A superseded row is history; it never advertises a next run.
    expect(residentRowHint(residentSummary({ state: "superseded" }), now)).toBe(
      "history",
    );
    expect(residentRowHint(residentSummary(), now)).toBe("No timer armed");
  });
});

describe("residentSourceSummary", () => {
  it("names the interval in human units", () => {
    expect(humanInterval(45)).toBe("45 s");
    expect(humanInterval(900)).toBe("15 min");
    expect(humanInterval(7200)).toBe("2 h");
    expect(
      residentSourceSummary([residentSource()]),
    ).toBe("every 15 min");
    expect(
      residentSourceSummary([
        residentSource(),
        residentSource({ sourceId: "source.2", config: { intervalSeconds: 7200 } }),
      ]),
    ).toBe("every 15 min · every 2 h");
  });

  it("distinguishes no source from a disabled one", () => {
    expect(residentSourceSummary([])).toBe("No trigger sources");
    expect(
      residentSourceSummary([residentSource({ enabled: false })]),
    ).toBe("No enabled trigger sources");
  });

  it("reads the interval config and rejects a foreign shape", () => {
    expect(intervalConfig(residentSource())).toEqual({
      schedule: { kind: "every", value: 900, unit: "seconds" },
      jitterSeconds: 0,
    });
    expect(
      intervalConfig(residentSource({ config: { intervalSeconds: 5 } })),
    ).toBeNull();
    expect(
      intervalConfig(residentSource({ kind: "watch", config: {} })),
    ).toBeNull();
  });

  it("reads the v2 schedules and normalises a legacy row for display", () => {
    const daily = residentSource({
      config: { schedule: { kind: "daily", at: "15:30" } },
    });
    expect(intervalConfig(daily)?.schedule).toEqual({
      kind: "daily",
      at: "15:30",
    });
    expect(residentSourceDetail(daily)).toBe("Daily at 15:30");
    // 900 stored seconds is a real legacy row: it must read as 15 minutes.
    expect(residentSourceDetail(residentSource())).toBe("Every 15 minutes");
    expect(
      residentSourceDetail(
        residentSource({
          config: {
            schedule: { kind: "every", value: 2, unit: "hours" },
            jitterSeconds: 5,
          },
        }),
      ),
    ).toBe("Every 2 hours · 5 s jitter");
  });

  it("picks the earliest armed wake among enabled sources", () => {
    expect(
      nextResidentRun([
        residentSource({ nextDueAtEpochMs: 300 }),
        residentSource({ sourceId: "source.2", nextDueAtEpochMs: 200 }),
        residentSource({
          sourceId: "source.3",
          enabled: false,
          nextDueAtEpochMs: 100,
        }),
      ]),
    ).toBe(200);
    expect(nextResidentRun([])).toBeNull();
  });
});

describe("resident formatting", () => {
  it("writes the clock label in local calendar parts", () => {
    const now = new Date(2026, 11, 6, 9, 0).getTime();
    expect(
      formatResidentTime(new Date(2026, 11, 6, 14, 5).getTime(), now),
    ).toBe("14:05");
    expect(
      formatResidentTime(new Date(2026, 11, 7, 9, 30).getTime(), now),
    ).toBe("2026-12-07 09:30");
  });

  it("keeps sub-cent spending visible", () => {
    expect(formatResidentCost(0)).toBe("$0.00");
    expect(formatResidentCost(2_000)).toBe("$0.0020");
    expect(formatResidentCost(1_500_000)).toBe("$1.50");
  });
});

describe("residentControlAvailability", () => {
  it("enables exactly the controls each state can use", () => {
    expect(residentControlAvailability("idle", 0, false)).toEqual({
      pause: true,
      resume: false,
      stopPass: false,
      clearQueue: false,
    });
    expect(residentControlAvailability("idle", 2, false).clearQueue).toBe(true);
    expect(residentControlAvailability("running", 0, false)).toEqual({
      pause: true,
      resume: false,
      stopPass: true,
      clearQueue: false,
    });
    expect(residentControlAvailability("paused", 1, false)).toEqual({
      pause: false,
      resume: true,
      stopPass: false,
      clearQueue: true,
    });
    expect(residentControlAvailability("completed", 5, false)).toEqual({
      pause: false,
      resume: false,
      stopPass: false,
      clearQueue: false,
    });
    // A restarted Run is history: every drive control is refused, even with a
    // stale queue depth left over from before the restart.
    expect(residentControlAvailability("superseded", 5, false)).toEqual({
      pause: false,
      resume: false,
      stopPass: false,
      clearQueue: false,
    });
  });

  it("disables every control while a command is in flight", () => {
    expect(residentControlAvailability("running", 4, true)).toEqual({
      pause: false,
      resume: false,
      stopPass: false,
      clearQueue: false,
    });
  });
});

describe("validateResidentDraft", () => {
  const valid: ResidentDraft = {
    ...emptyResidentDraft,
    title: "Inbox triage",
    workflowId: "workflow.triage",
  };

  it("accepts the defaults and omits an empty budget and source list", () => {
    expect(validateResidentDraft(valid)).toEqual({
      errors: {},
      payload: {
        title: "Inbox triage",
        workflowId: "workflow.triage",
        projectId: null,
        providerRetryLimit: 10,
        sources: [],
      },
    });
  });

  it("names the field that is wrong instead of dispatching", () => {
    const result = validateResidentDraft({
      ...valid,
      title: "   ",
      workflowId: "",
      dailyBudgetUsd: "-1",
      providerRetryLimit: "0",
      intervalEnabled: true,
      intervalSeconds: "10",
    });
    expect(result.payload).toBeNull();
    expect(Object.keys(result.errors).sort()).toEqual([
      "dailyBudgetUsd",
      "intervalSeconds",
      "providerRetryLimit",
      "title",
      "workflowId",
    ]);
  });

  it("sends the interval source and its override when a timer is enabled", () => {
    const result = validateResidentDraft({
      ...valid,
      dailyBudgetUsd: "2.5",
      intervalEnabled: true,
      intervalSeconds: "900",
      sourcePrompt: "Audit {source} at {time}",
    });
    expect(result.errors).toEqual({});
    expect(result.payload).toEqual({
      title: "Inbox triage",
      workflowId: "workflow.triage",
      projectId: null,
      dailyBudgetUsdPerDay: 2.5,
      providerRetryLimit: 10,
      sources: [
        {
          kind: "interval",
          config: {
            schedule: { kind: "every", value: 15, unit: "minutes" },
            jitterSeconds: 0,
          },
          prompt: "Audit {source} at {time}",
        },
      ],
    });
  });

  it("sends the Resident prompt at the top level so every trigger uses it", () => {
    const result = validateResidentDraft({
      ...valid,
      residentPrompt: "  Check {source} at {time}.  ",
      intervalEnabled: true,
      intervalSeconds: "900",
    });
    expect(result.errors).toEqual({});
    expect(result.payload).toMatchObject({
      prompt: "Check {source} at {time}.",
      sources: [
        {
          kind: "interval",
          config: {
            schedule: { kind: "every", value: 15, unit: "minutes" },
            jitterSeconds: 0,
          },
        },
      ],
    });
    // A blank field adds no key at all rather than an empty prompt.
    expect(
      validateResidentDraft({ ...valid, residentPrompt: "   " }).payload,
    ).not.toHaveProperty("prompt");
  });

  it("refuses a Resident prompt over 8 KiB instead of truncating it", () => {
    const result = validateResidentDraft({
      ...valid,
      residentPrompt: "a".repeat(MAX_RESIDENT_PROMPT_BYTES + 1),
    });
    expect(result.payload).toBeNull();
    expect(result.errors.residentPrompt).toBe(
      "A Resident prompt is at most 8192 bytes (8 KiB).",
    );
    expect(
      validateResidentDraft({
        ...valid,
        residentPrompt: "a".repeat(MAX_RESIDENT_PROMPT_BYTES),
      }).payload,
    ).not.toBeNull();
  });

  it("refuses an interval outside the store's bounds", () => {
    expect(
      validateResidentDraft({
        ...valid,
        intervalEnabled: true,
        intervalSeconds: "604801",
      }).errors.intervalSeconds,
    ).toBeDefined();
    expect(
      validateResidentDraft({
        ...valid,
        intervalEnabled: true,
        intervalSeconds: "29",
      }).errors.intervalSeconds,
    ).toBeDefined();
  });

  it("allows a zero budget, which is a real ceiling", () => {
    expect(
      validateResidentDraft({ ...valid, dailyBudgetUsd: "0" }).payload,
    ).toMatchObject({ dailyBudgetUsdPerDay: 0 });
  });
});

describe("source summaries for every kind", () => {
  it("names a watch and an API source in their own terms", () => {
    expect(
      residentSourceSummary([
        residentSource({
          kind: "watch",
          config: { root: "/tmp/inbox", settleMs: 800 },
        }),
        residentSource({ sourceId: "source.2", kind: "api", config: {} }),
      ]),
    ).toBe("folder watch · local API");
    expect(
      residentSourceDetail(
        residentSource({
          kind: "watch",
          config: {
            root: "/tmp/inbox",
            recursive: false,
            ignoreGlobs: [],
            settleMs: 1500,
          },
        }),
      ),
    ).toBe("/tmp/inbox · top level only · settles after 1500 ms");
    expect(
      residentSourceDetail(
        residentSource({ kind: "api", config: {} }),
      ),
    ).toMatch(/Loopback listener/);
  });

  it("reads the watch config and reports the store's defaults", () => {
    expect(watchConfig(residentSource())).toBeNull();
    expect(
      watchConfig(
        residentSource({ kind: "watch", config: { root: "/tmp/inbox" } }),
      ),
    ).toEqual({
      root: "/tmp/inbox",
      recursive: true,
      ignoreGlobs: [],
      settleMs: 800,
    });
    expect(apiSource([residentSource()])).toBeUndefined();
    expect(
      apiSource([
        residentSource({ kind: "api", config: {}, enabled: true }),
      ])?.kind,
    ).toBe("api");
  });
});

describe("validateSourceDraft", () => {
  it("sends an every schedule in the unit the user chose", () => {
    const validation = validateSourceDraft({
      ...sourceDraftFor("interval"),
      everyValue: "15",
      everyUnit: "minutes",
      jitterSeconds: "5",
      prompt: "Audit {source}",
    });
    expect(validation.errors).toEqual({});
    expect(validation.input).toEqual({
      kind: "interval",
      enabled: true,
      config: {
        schedule: { kind: "every", value: 15, unit: "minutes" },
        jitterSeconds: 5,
      },
      prompt: "Audit {source}",
    });
  });

  it("sends a daily schedule as a local wall time", () => {
    const validation = validateSourceDraft({
      ...sourceDraftFor("interval"),
      scheduleKind: "daily",
      dailyAt: "15:30",
    });
    expect(validation.errors).toEqual({});
    expect(validation.input?.config).toEqual({
      schedule: { kind: "daily", at: "15:30" },
      jitterSeconds: 0,
    });
  });

  it("refuses a malformed daily time before dispatching", () => {
    expect(
      validateSourceDraft({
        ...sourceDraftFor("interval"),
        scheduleKind: "daily",
        dailyAt: "25:00",
      }).errors.dailyAt,
    ).toBe("Use a 24-hour time such as 09:30.");
  });

  it("refuses a period outside 30 seconds..30 days and jitter beyond 30", () => {
    expect(
      validateSourceDraft({
        ...sourceDraftFor("interval"),
        everyValue: "29",
        everyUnit: "seconds",
      }).errors.everyValue,
    ).toBe("Choose a period from 30 seconds to 30 days.");
    expect(
      validateSourceDraft({
        ...sourceDraftFor("interval"),
        everyValue: "31",
        everyUnit: "days",
      }).errors.everyValue,
    ).toBe("Choose a period from 30 seconds to 30 days.");
    expect(
      validateSourceDraft({ ...sourceDraftFor("interval"), jitterSeconds: "31" })
        .errors.jitterSeconds,
    ).toBeDefined();
    expect(validateSourceDraft({ ...sourceDraftFor("interval"), jitterSeconds: "x" }).input).toBeNull();
  });

  it("sends a watch root, its scope, globs and settle window", () => {
    const validation = validateSourceDraft({
      ...sourceDraftFor("watch"),
      root: "/home/timo/inbox",
      recursive: false,
      ignoreGlobs: ".git/**\n*.tmp, build/**",
      settleMs: "1200",
      enabled: false,
    });
    expect(validation.errors).toEqual({});
    expect(validation.input).toEqual({
      kind: "watch",
      enabled: false,
      config: {
        root: "/home/timo/inbox",
        recursive: false,
        settleMs: 1200,
        ignoreGlobs: [".git/**", "*.tmp", "build/**"],
      },
    });
  });

  it("leaves the glob list out when the editor is empty", () => {
    expect(
      validateSourceDraft({
        ...sourceDraftFor("watch"),
        root: "/home/timo/inbox",
      }).input?.config,
    ).toEqual({ root: "/home/timo/inbox", recursive: true, settleMs: 800 });
  });

  it("refuses a relative root and a settle window outside 100..10000", () => {
    const invalid = validateSourceDraft({
      ...sourceDraftFor("watch"),
      root: "relative/folder",
      settleMs: "99",
    });
    expect(invalid.input).toBeNull();
    expect(invalid.errors.root).toBeDefined();
    expect(invalid.errors.settleMs).toBeDefined();
    expect(
      validateSourceDraft({ ...sourceDraftFor("watch"), root: "" }).errors.root,
    ).toBeDefined();
  });

  it("sends an API source with an empty config and its enabled flag", () => {
    expect(validateSourceDraft(sourceDraftFor("api"))).toEqual({
      errors: {},
      input: { kind: "api", enabled: true, config: {} },
    });
    expect(
      validateSourceDraft({ ...sourceDraftFor("api"), enabled: false }).input,
    ).toMatchObject({ kind: "api", enabled: false });
  });

  it("keeps the stored source id when editing", () => {
    const source = residentSource({
      kind: "watch",
      config: { root: "/tmp/inbox", settleMs: 900 },
    });
    expect(
      validateSourceDraft(sourceDraftFor("watch", source)).input?.sourceId,
    ).toBe("source.1");
  });
});

describe("validateResidentSettings", () => {
  const draft = {
    title: "Nightly audit",
    dailyBudgetUsd: "",
    providerRetryLimit: "10",
    prompt: "",
  };

  it("clears the ceiling with an empty budget and keeps the retry limit", () => {
    expect(validateResidentSettings(draft)).toEqual({
      errors: {},
      payload: {
        title: "Nightly audit",
        dailyBudgetUsdPerDay: null,
        providerRetryLimit: 10,
        prompt: null,
      },
    });
  });

  it("sends the entered ceiling", () => {
    expect(
      validateResidentSettings({ ...draft, dailyBudgetUsd: "2.5" }).payload,
    ).toMatchObject({ dailyBudgetUsdPerDay: 2.5 });
  });

  it("sends the Resident prompt and clears it with an empty field", () => {
    expect(
      validateResidentSettings({
        ...draft,
        prompt: "  Check {source} at {time}.  ",
      }).payload,
    ).toMatchObject({ prompt: "Check {source} at {time}." });
    expect(validateResidentSettings({ ...draft, prompt: "" }).payload).toMatchObject({
      prompt: null,
    });
    expect(validateResidentSettings({ ...draft, prompt: " \n " }).payload).toMatchObject({
      prompt: null,
    });
  });

  it("refuses a prompt over 8 KiB instead of truncating it", () => {
    const invalid = validateResidentSettings({
      ...draft,
      prompt: "a".repeat(MAX_RESIDENT_PROMPT_BYTES + 1),
    });
    expect(invalid.payload).toBeNull();
    expect(invalid.errors.prompt).toBe(
      "A Resident prompt is at most 8192 bytes (8 KiB).",
    );
    expect(
      validateResidentSettings({
        ...draft,
        prompt: "a".repeat(MAX_RESIDENT_PROMPT_BYTES),
      }).payload,
    ).not.toBeNull();
  });

  it("refuses an empty title, a negative budget and a retry limit outside 1..50", () => {
    const invalid = validateResidentSettings({
      title: "  ",
      dailyBudgetUsd: "-1",
      providerRetryLimit: "51",
      prompt: "",
    });
    expect(invalid.payload).toBeNull();
    expect(Object.keys(invalid.errors).sort()).toEqual([
      "dailyBudgetUsd",
      "providerRetryLimit",
      "title",
    ]);
    expect(
      validateResidentSettings({ ...draft, providerRetryLimit: "0" }).errors
        .providerRetryLimit,
    ).toBeDefined();
  });

  it("reads the stored settings into the form", () => {
    expect(
      residentSettingsDraft(
        residentSnapshot({
          dailyBudgetUsdPerDay: 3,
          prompt: "Check {source} every morning.",
        }).resident,
      ),
    ).toEqual({
      title: "Nightly audit",
      dailyBudgetUsd: "3",
      providerRetryLimit: "10",
      prompt: "Check {source} every morning.",
    });
    expect(
      residentSettingsDraft(residentSnapshot().resident).prompt,
    ).toBe("");
  });
});

describe("health helpers", () => {
  it("computes the budget bar from the stored accrual", () => {
    expect(
      residentBudgetProgress(
        residentSnapshot({ totalMicros: 500_000, budgetMicros: 2_000_000 }),
      ),
    ).toEqual({
      spentMicros: 500_000,
      budgetMicros: 2_000_000,
      remainingMicros: 1_500_000,
      percent: 25,
    });
    expect(residentBudgetProgress(residentSnapshot())).toBeNull();
  });

  it("clamps a spent budget to a full bar", () => {
    expect(
      residentBudgetProgress(
        residentSnapshot({ totalMicros: 3_000_000, budgetMicros: 2_000_000 }),
      )?.percent,
    ).toBe(100);
  });

  it("states the last pass or that none ran", () => {
    expect(residentLastPassLabel(residentSnapshot().resident)).toBe("No pass yet");
    expect(
      residentLastPassLabel({
        ...residentSnapshot().resident,
        lastPassStartedAtEpochMs: 1_700_000_000_000,
        lastPassFinishedAtEpochMs: 1_700_000_060_000,
        lastPassOutcome: "completed",
      }, 1_700_000_120_000),
    ).toMatch(/^started .+ · finished .+ · completed$/u);
  });

  it("writes durations in workbench units", () => {
    expect(formatResidentDuration(0.4)).toBe("<1 s");
    expect(formatResidentDuration(12)).toBe("12 s");
    expect(formatResidentDuration(185)).toBe("3 min 5 s");
    expect(formatResidentDuration(7200)).toBe("2 h");
    expect(formatResidentDuration(-1)).toBe("unknown");
  });
});

describe("residentComposerGate", () => {
  it("lets an idle, running or user-paused Resident send", () => {
    expect(residentComposerGate(null)).toBeNull();
    expect(residentComposerGate(residentSnapshot({ state: "idle" }))).toBeNull();
    expect(residentComposerGate(residentSnapshot({ state: "running" }))).toBeNull();
    expect(
      residentComposerGate(residentSnapshot({ state: "paused", pauseReason: "user" })),
    ).toBeNull();
  });

  it("refuses a completed Resident", () => {
    expect(residentComposerGate(residentSnapshot({ state: "completed" }))).toMatch(
      /complete/u,
    );
  });

  it("names the new Run for a restarted one", () => {
    expect(
      residentComposerGate(residentSnapshot({ state: "superseded" })),
    ).toBe("This run was restarted; continue in the new Run.");
  });

  it("states every pause the user did not ask for", () => {
    for (const reason of [
      "provider_failure",
      "configuration",
      "budget",
      "dependency",
      "interrupted",
    ] as const) {
      const gate = residentComposerGate(
        residentSnapshot({
          state: "paused",
          pauseReason: reason,
          pauseDetail: "It stopped itself",
        }),
      );
      expect(gate).toMatch(/Resume the Resident explicitly/u);
      expect(gate).toMatch(/It stopped itself/u);
    }
  });
});

describe("residentTransitionNotice", () => {
  const paused = residentSnapshot({
    state: "paused",
    pauseReason: "budget",
    pauseDetail: "Daily budget exhausted",
  });

  it("says nothing on the first read or another Resident", () => {
    expect(residentTransitionNotice(null, paused)).toBeNull();
    expect(
      residentTransitionNotice(
        { chatId: "chat.other", state: "idle", pauseReason: null },
        paused,
      ),
    ).toBeNull();
  });

  it("says nothing when the same state is re-read by the poll", () => {
    expect(
      residentTransitionNotice(residentNoticeState(paused), residentSnapshot({
        state: "paused",
        pauseReason: "budget",
        pauseDetail: "Daily budget exhausted",
      })),
    ).toBeNull();
  });

  it("announces a failure pause with its detail", () => {
    expect(
      residentTransitionNotice(
        { chatId: "chat.resident", state: "running", pauseReason: null },
        paused,
      ),
    ).toEqual({
      title: "Resident paused",
      body: "Nightly audit — Daily budget exhausted",
    });
  });

  it("announces completion and stays quiet for a user pause", () => {
    expect(
      residentTransitionNotice(
        { chatId: "chat.resident", state: "running", pauseReason: null },
        residentSnapshot({ state: "completed" }),
      ),
    ).toEqual({
      title: "Resident completed",
      body: "Nightly audit reached its completion node and will not run again.",
    });
    expect(
      residentTransitionNotice(
        { chatId: "chat.resident", state: "running", pauseReason: null },
        residentSnapshot({ state: "paused", pauseReason: "user" }),
      ),
    ).toBeNull();
  });
});

describe("schedule draft conversion", () => {
  it("shows a legacy 900 second row as Every 15 minutes", () => {
    const draft = sourceDraftFor("interval", residentSource());
    expect(draft.scheduleKind).toBe("every");
    expect(draft.everyValue).toBe("15");
    expect(draft.everyUnit).toBe("minutes");
  });

  it("shows a stored daily schedule as a time field", () => {
    const draft = sourceDraftFor(
      "interval",
      residentSource({ config: { schedule: { kind: "daily", at: "06:05" } } }),
    );
    expect(draft.scheduleKind).toBe("daily");
    expect(draft.dailyAt).toBe("06:05");
  });

  it("opens a new timer at a sane every-schedule", () => {
    const draft = sourceDraftFor("interval");
    expect(draft.scheduleKind).toBe("every");
    expect(draft.everyValue).toBe("15");
    expect(draft.everyUnit).toBe("minutes");
    expect(draft.jitterSeconds).toBe("0");
  });

  it("expresses a period in the largest unit that divides it", () => {
    expect(largestScheduleUnit(90_000)).toEqual({ value: 90, unit: "seconds" });
    expect(largestScheduleUnit(900_000)).toEqual({ value: 15, unit: "minutes" });
    expect(largestScheduleUnit(7_200_000)).toEqual({ value: 2, unit: "hours" });
    expect(largestScheduleUnit(172_800_000)).toEqual({ value: 2, unit: "days" });
    expect(
      residentScheduleLabel({ kind: "every", value: 1, unit: "minutes" }),
    ).toBe("Every 1 minute");
  });
});

describe("formatCountdown", () => {
  it("uses the coarsest useful unit at every boundary", () => {
    expect(formatCountdown(2 * 86_400_000 + 4 * 3_600_000)).toBe("in 2 d 4 h");
    expect(formatCountdown(2 * 86_400_000)).toBe("in 2 d");
    expect(formatCountdown(3 * 3_600_000 + 12 * 60_000)).toBe("in 3 h 12 min");
    expect(formatCountdown(3 * 3_600_000)).toBe("in 3 h");
    expect(formatCountdown(14 * 60_000)).toBe("in 14 min");
    expect(formatCountdown(59_000)).toBe("in 59 s");
    expect(formatCountdown(42_000)).toBe("in 42 s");
    expect(formatCountdown(0)).toBe("due now");
    expect(formatCountdown(-5_000)).toBe("due now");
  });
});

describe("residentRunCue", () => {
  const now = new Date(2026, 11, 6, 12, 0).getTime();

  it("counts down to the next boundary", () => {
    expect(residentRunCue("idle", now + 14 * 60_000, now).label).toBe(
      "Next run: in 14 min",
    );
    expect(residentRunCue("idle", now + 14 * 60_000, now).title).toContain(
      "Next scheduled run at",
    );
    expect(residentRunCue("idle", now + 14 * 60_000, now).title).toContain(
      "in 14 min",
    );
  });

  it("never counts down for a pass that cannot run", () => {
    expect(residentRunCue("running", now + 60_000, now).label).toBe(
      "Running now",
    );
    expect(residentRunCue("paused", now + 60_000, now).label).toBe("Paused");
    expect(residentRunCue("completed", now + 60_000, now).label).toBe(
      "Completed",
    );
    expect(residentRunCue("superseded", now + 60_000, now).label).toBe(
      "Restarted",
    );
    expect(residentRunCue("idle", null, now).label).toBe("Manual");
    expect(residentRunCue("idle", now - 1_000, now).label).toBe(
      "Next run: due now",
    );
  });
});

describe("residentStartNowAvailability", () => {
  it("allows idle, running and a user pause", () => {
    expect(residentStartNowAvailability(residentSnapshot(), false).enabled).toBe(
      true,
    );
    expect(
      residentStartNowAvailability(residentSnapshot({ state: "running" }), false)
        .enabled,
    ).toBe(true);
    expect(
      residentStartNowAvailability(
        residentSnapshot({ state: "paused", pauseReason: "user" }),
        false,
      ).enabled,
    ).toBe(true);
  });

  it("names the reason a start cannot happen", () => {
    expect(
      residentStartNowAvailability(
        residentSnapshot({ state: "completed" }),
        false,
      ),
    ).toEqual({
      enabled: false,
      reason: "A completed Resident cannot start another pass",
    });
    const paused = residentStartNowAvailability(
      residentSnapshot({
        state: "paused",
        pauseReason: "budget",
        pauseDetail: "Daily budget exhausted.",
      }),
      false,
    );
    expect(paused.enabled).toBe(false);
    expect(paused.reason).toContain("Daily budget exhausted");
    expect(paused.reason).toContain("resume before starting a pass");
    expect(
      residentStartNowAvailability(residentSnapshot(), true).enabled,
    ).toBe(false);
    expect(
      residentStartNowAvailability(
        residentSnapshot({ state: "superseded" }),
        false,
      ),
    ).toEqual({ enabled: false, reason: RESIDENT_SUPERSEDED_REASON });
  });
});

describe("residentRestartAvailability", () => {
  it("allows a restart from idle, running, paused and completed", () => {
    for (const state of ["idle", "running", "paused", "completed"] as const)
      expect(residentRestartAvailability(state, false)).toEqual({
        enabled: true,
        reason: null,
      });
  });

  it("refuses a restart while a command settles or after a restart", () => {
    expect(residentRestartAvailability("idle", true)).toEqual({
      enabled: false,
      reason: "Wait for the Resident command to settle",
    });
    expect(residentRestartAvailability("superseded", false)).toEqual({
      enabled: false,
      reason: RESIDENT_SUPERSEDED_REASON,
    });
  });
});
