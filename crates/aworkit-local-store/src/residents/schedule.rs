//! Interval schedule model: the `every` and `daily` shapes behind one parser.
//!
//! An interval source's stored config is either the v2 shape
//!
//! ```json
//! { "schedule": { "kind": "every", "value": 15, "unit": "minutes" }, "jitterSeconds": 0 }
//! { "schedule": { "kind": "daily", "at": "15:30" }, "jitterSeconds": 0 }
//! ```
//!
//! or the legacy `{ "intervalSeconds": 900 }`, which means `every 900 seconds`.
//! Both normalize into [`IntervalSchedule`], so structural validation here and
//! the evaluator in the desktop runtime can never disagree about what a stored
//! row means.
//!
//! A `daily` schedule is a wall-clock anchor, not a duration: it names a local
//! time of day, and the evaluator turns it into the next local occurrence. The
//! offset arithmetic therefore lives next to the evaluator, which is the only
//! place that reads a clock; this module stays a pure parser.

use serde_json::{Map, Value, json};

/// Shortest accepted period for the v2 `every` kind, in milliseconds.
pub const MIN_EVERY_MILLIS: i64 = 30_000;
/// Longest accepted period for the v2 `every` kind (30 days), in milliseconds.
pub const MAX_EVERY_MILLIS: i64 = 30 * 24 * 60 * 60 * 1_000;
/// Shortest accepted legacy `intervalSeconds` (specification §5).
pub const MIN_LEGACY_INTERVAL_SECONDS: u64 = 30;
/// Longest accepted legacy `intervalSeconds` (seven days).
pub const MAX_LEGACY_INTERVAL_SECONDS: u64 = 604_800;
/// Longest accepted startup jitter, in seconds.
pub const MAX_JITTER_SECONDS: u64 = 30;

/// A unit an `every` schedule can be expressed in.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScheduleUnit {
    Seconds,
    Minutes,
    Hours,
    Days,
}

impl ScheduleUnit {
    /// Every unit, shortest first.
    pub const ALL: [Self; 4] = [Self::Seconds, Self::Minutes, Self::Hours, Self::Days];

    /// The wire name serde stores and the UI spells.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Seconds => "seconds",
            Self::Minutes => "minutes",
            Self::Hours => "hours",
            Self::Days => "days",
        }
    }

    /// Parses the wire name; `None` for anything else.
    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|unit| unit.as_str() == value)
    }

    /// How many milliseconds one of this unit is.
    pub fn millis(self) -> i64 {
        match self {
            Self::Seconds => 1_000,
            Self::Minutes => 60_000,
            Self::Hours => 3_600_000,
            Self::Days => 86_400_000,
        }
    }
}

/// What an interval source's config means: a fixed period, or a local time of
/// day.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IntervalSchedule {
    /// Fixed-rate: every `period_millis` milliseconds from the stored cursor.
    Every { period_millis: i64 },
    /// Daily at `hour:minute` on the host's local wall clock.
    Daily { hour: u8, minute: u8 },
}

impl IntervalSchedule {
    /// The fixed period, or `None` for a wall-clock schedule.
    pub fn period_millis(self) -> Option<i64> {
        match self {
            Self::Every { period_millis } => Some(period_millis),
            Self::Daily { .. } => None,
        }
    }
}

/// A config this parser refuses, with the field that carries the fault.
///
/// The field is the JSON path a caller can point at, exactly like the other
/// Resident config refusals (`config.schedule.at`, `config.intervalSeconds`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InvalidSchedule {
    pub field: &'static str,
    pub reason: String,
}

impl InvalidSchedule {
    fn new(field: &'static str, reason: impl Into<String>) -> Self {
        Self {
            field,
            reason: reason.into(),
        }
    }
}

/// Parses a stored interval config into the schedule it means.
///
/// Accepts the v2 `schedule` object and the legacy `intervalSeconds`; refuses a
/// config that carries both, because acting on either one would silently ignore
/// what the caller wrote.
pub fn interval_schedule(config: &Map<String, Value>) -> Result<IntervalSchedule, InvalidSchedule> {
    match (config.get("schedule"), config.get("intervalSeconds")) {
        (Some(_), Some(_)) => Err(InvalidSchedule::new(
            "config.schedule",
            "a source carries either a schedule or the legacy intervalSeconds, never both",
        )),
        (Some(schedule), None) => schedule_from_json(schedule),
        (None, Some(seconds)) => legacy_schedule(seconds),
        (None, None) => Err(InvalidSchedule::new(
            "config.schedule",
            "is required (or the legacy intervalSeconds)",
        )),
    }
}

/// The startup jitter bound a config declares, in seconds (`0` when absent).
pub fn jitter_seconds(config: &Map<String, Value>) -> Result<u64, InvalidSchedule> {
    let Some(value) = config.get("jitterSeconds") else {
        return Ok(0);
    };
    let jitter = value
        .as_u64()
        .ok_or_else(|| InvalidSchedule::new("config.jitterSeconds", "must be an integer"))?;
    if jitter > MAX_JITTER_SECONDS {
        return Err(InvalidSchedule::new(
            "config.jitterSeconds",
            format!("must be between 0 and {MAX_JITTER_SECONDS}"),
        ));
    }
    Ok(jitter)
}

/// Rewrites a schedule into the canonical v2 config shape.
///
/// Applied on every write, so a source created through the command surface
/// states one shape regardless of what its caller sent. An `every` period is
/// expressed in the largest unit that divides it, so `900` seconds stores as
/// `15 minutes` and reads back as what an operator would have chosen.
pub fn normalize_interval_config(schedule: IntervalSchedule, jitter_seconds: u64) -> Value {
    let schedule = match schedule {
        IntervalSchedule::Every { period_millis } => {
            let (value, unit) = ScheduleUnit::ALL
                .into_iter()
                .rev()
                .find_map(|unit| {
                    let value = period_millis / unit.millis();
                    (value > 0 && period_millis % unit.millis() == 0).then_some((value, unit))
                })
                .unwrap_or((period_millis / 1_000, ScheduleUnit::Seconds));
            json!({ "kind": "every", "value": value, "unit": unit.as_str() })
        }
        IntervalSchedule::Daily { hour, minute } => {
            json!({ "kind": "daily", "at": format!("{hour:02}:{minute:02}") })
        }
    };
    json!({ "schedule": schedule, "jitterSeconds": jitter_seconds })
}

/// Parses one v2 `schedule` object.
fn schedule_from_json(value: &Value) -> Result<IntervalSchedule, InvalidSchedule> {
    let Some(object) = value.as_object() else {
        return Err(InvalidSchedule::new(
            "config.schedule",
            "must be a JSON object",
        ));
    };
    let kind = object.get("kind").and_then(Value::as_str).ok_or_else(|| {
        InvalidSchedule::new(
            "config.schedule.kind",
            "is required and must be \"every\" or \"daily\"",
        )
    })?;
    match kind {
        "every" => every_schedule(object),
        "daily" => daily_schedule(object),
        other => Err(InvalidSchedule::new(
            "config.schedule.kind",
            format!("unknown schedule kind {other:?}; expected \"every\" or \"daily\""),
        )),
    }
}

/// Parses `{ "kind": "every", "value": n, "unit": "..." }`.
fn every_schedule(object: &Map<String, Value>) -> Result<IntervalSchedule, InvalidSchedule> {
    let value = object
        .get("value")
        .and_then(Value::as_u64)
        .filter(|value| *value > 0)
        .ok_or_else(|| {
            InvalidSchedule::new(
                "config.schedule.value",
                "is required and must be a positive integer",
            )
        })?;
    let unit = object.get("unit").and_then(Value::as_str).ok_or_else(|| {
        InvalidSchedule::new(
            "config.schedule.unit",
            "is required and must be seconds, minutes, hours or days",
        )
    })?;
    let unit = ScheduleUnit::parse(unit).ok_or_else(|| {
        InvalidSchedule::new(
            "config.schedule.unit",
            format!("unknown unit {unit:?}; expected seconds, minutes, hours or days"),
        )
    })?;
    let period_millis = i64::try_from(value)
        .ok()
        .and_then(|value| value.checked_mul(unit.millis()))
        .ok_or_else(|| {
            InvalidSchedule::new(
                "config.schedule.value",
                "is too large to convert to a period",
            )
        })?;
    if !(MIN_EVERY_MILLIS..=MAX_EVERY_MILLIS).contains(&period_millis) {
        return Err(InvalidSchedule::new(
            "config.schedule",
            format!(
                "an every schedule must total between {} seconds and {} days (got {})",
                MIN_EVERY_MILLIS / 1_000,
                MAX_EVERY_MILLIS / 86_400_000,
                describe_period(period_millis)
            ),
        ));
    }
    Ok(IntervalSchedule::Every { period_millis })
}

/// Parses `{ "kind": "daily", "at": "HH:MM" }`.
fn daily_schedule(object: &Map<String, Value>) -> Result<IntervalSchedule, InvalidSchedule> {
    let at = object.get("at").and_then(Value::as_str).ok_or_else(|| {
        InvalidSchedule::new(
            "config.schedule.at",
            "is required and must be a 24-hour HH:MM time",
        )
    })?;
    let (hour, minute) = parse_daily_at(at).ok_or_else(|| {
        InvalidSchedule::new(
            "config.schedule.at",
            format!("must be a 24-hour HH:MM time, not {at:?}"),
        )
    })?;
    Ok(IntervalSchedule::Daily { hour, minute })
}

/// Parses the legacy `intervalSeconds` shape as `every n seconds`.
fn legacy_schedule(value: &Value) -> Result<IntervalSchedule, InvalidSchedule> {
    let seconds = value
        .as_u64()
        .ok_or_else(|| InvalidSchedule::new("config.intervalSeconds", "must be an integer"))?;
    if !(MIN_LEGACY_INTERVAL_SECONDS..=MAX_LEGACY_INTERVAL_SECONDS).contains(&seconds) {
        return Err(InvalidSchedule::new(
            "config.intervalSeconds",
            format!(
                "must be between {MIN_LEGACY_INTERVAL_SECONDS} and {MAX_LEGACY_INTERVAL_SECONDS}"
            ),
        ));
    }
    let period_millis = i64::try_from(seconds)
        .map(|seconds| seconds.saturating_mul(1_000))
        .unwrap_or(i64::MAX);
    Ok(IntervalSchedule::Every { period_millis })
}

/// Parses `HH:MM` on a 24-hour clock.
///
/// Deliberately strict: exactly five ASCII bytes with the colon in the middle,
/// hours `00..=23` and minutes `00..=59`. `5:30`, `05:30:00`, `24:00` and any
/// non-digit form are refused rather than interpreted.
fn parse_daily_at(value: &str) -> Option<(u8, u8)> {
    let bytes = value.as_bytes();
    if bytes.len() != 5 || bytes[2] != b':' {
        return None;
    }
    let digit = |byte: u8| byte.is_ascii_digit().then(|| byte - b'0');
    let hour = digit(bytes[0])? * 10 + digit(bytes[1])?;
    let minute = digit(bytes[3])? * 10 + digit(bytes[4])?;
    (hour < 24 && minute < 60).then_some((hour, minute))
}

/// A period for a human-readable refusal, in the largest unit that divides it.
fn describe_period(period_millis: i64) -> String {
    ScheduleUnit::ALL
        .into_iter()
        .rev()
        .find_map(|unit| {
            let value = period_millis / unit.millis();
            (value > 0 && period_millis % unit.millis() == 0)
                .then(|| format!("{value} {}", unit.as_str()))
        })
        .unwrap_or_else(|| format!("{period_millis} milliseconds"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(value: Value) -> Map<String, Value> {
        value.as_object().cloned().expect("a config object")
    }

    fn schedule(value: Value) -> IntervalSchedule {
        interval_schedule(&config(value)).expect("a valid schedule")
    }

    fn refusal(value: Value) -> InvalidSchedule {
        interval_schedule(&config(value)).expect_err("a refused schedule")
    }

    #[test]
    fn every_unit_converts_to_one_period() {
        let cases = [
            ("seconds", 45_u64, 45_000_i64),
            ("minutes", 15, 900_000),
            ("hours", 6, 21_600_000),
            ("days", 30, 2_592_000_000),
        ];
        for (unit, value, expected) in cases {
            assert_eq!(
                schedule(json!({ "schedule": { "kind": "every", "value": value, "unit": unit } })),
                IntervalSchedule::Every {
                    period_millis: expected
                },
                "{value} {unit}"
            );
        }
        // The bounds themselves are accepted; one step outside is refused.
        assert_eq!(
            schedule(json!({ "schedule": { "kind": "every", "value": 30, "unit": "seconds" } })),
            IntervalSchedule::Every {
                period_millis: 30_000
            }
        );
        let too_short = refusal(json!({
            "schedule": { "kind": "every", "value": 29, "unit": "seconds" }
        }));
        assert_eq!(too_short.field, "config.schedule");
        assert!(too_short.reason.contains("30 seconds"), "{too_short:?}");
        // Exactly 30 days is accepted; one minute more is not.
        assert_eq!(
            schedule(json!({
                "schedule": { "kind": "every", "value": 43_200, "unit": "minutes" }
            })),
            IntervalSchedule::Every {
                period_millis: 30 * 86_400_000
            }
        );
        let too_long = refusal(json!({
            "schedule": { "kind": "every", "value": 43_201, "unit": "minutes" },
            "jitterSeconds": 0
        }));
        assert_eq!(too_long.field, "config.schedule");
        assert!(too_long.reason.contains("30 days"), "{too_long:?}");
    }

    #[test]
    fn the_legacy_interval_seconds_shape_means_every_n_seconds() {
        assert_eq!(
            schedule(json!({ "intervalSeconds": 60 })),
            IntervalSchedule::Every {
                period_millis: 60_000
            }
        );
        assert_eq!(
            schedule(json!({ "intervalSeconds": 604_800, "jitterSeconds": 5 })),
            IntervalSchedule::Every {
                period_millis: 604_800_000
            }
        );
        for seconds in [json!(29), json!(604_801), json!("600"), json!(-60)] {
            let refused = refusal(json!({ "intervalSeconds": seconds }));
            assert_eq!(refused.field, "config.intervalSeconds", "{seconds}");
        }
    }

    #[test]
    fn a_config_that_carries_both_shapes_is_refused() {
        let refused = refusal(json!({
            "intervalSeconds": 60,
            "schedule": { "kind": "every", "value": 1, "unit": "minutes" }
        }));
        assert_eq!(refused.field, "config.schedule");
        assert!(refused.reason.contains("never both"), "{refused:?}");
    }

    #[test]
    fn malformed_schedules_are_refused_with_their_field() {
        let cases = [
            (json!({}), "config.schedule"),
            (json!({ "intervalSeconds": null }), "config.intervalSeconds"),
            (json!({ "schedule": "daily" }), "config.schedule"),
            (json!({ "schedule": {} }), "config.schedule.kind"),
            (
                json!({ "schedule": { "kind": "cron", "at": "15:30" } }),
                "config.schedule.kind",
            ),
            (
                json!({ "schedule": { "kind": "every", "unit": "seconds" } }),
                "config.schedule.value",
            ),
            (
                json!({ "schedule": { "kind": "every", "value": 0, "unit": "seconds" } }),
                "config.schedule.value",
            ),
            (
                json!({ "schedule": { "kind": "every", "value": 1.5, "unit": "seconds" } }),
                "config.schedule.value",
            ),
            (
                json!({ "schedule": { "kind": "every", "value": 5 } }),
                "config.schedule.unit",
            ),
            (
                json!({ "schedule": { "kind": "every", "value": 5, "unit": "weeks" } }),
                "config.schedule.unit",
            ),
            (
                json!({ "schedule": { "kind": "every", "value": 9_999_999_999_999_i64, "unit": "days" } }),
                "config.schedule.value",
            ),
            (
                json!({ "schedule": { "kind": "daily" } }),
                "config.schedule.at",
            ),
            (
                json!({ "schedule": { "kind": "daily", "at": "24:00" } }),
                "config.schedule.at",
            ),
            (
                json!({ "schedule": { "kind": "daily", "at": "09:60" } }),
                "config.schedule.at",
            ),
            (
                json!({ "schedule": { "kind": "daily", "at": "5:30" } }),
                "config.schedule.at",
            ),
            (
                json!({ "schedule": { "kind": "daily", "at": "09:30:00" } }),
                "config.schedule.at",
            ),
            (
                json!({ "schedule": { "kind": "daily", "at": "ab:cd" } }),
                "config.schedule.at",
            ),
        ];
        for (value, field) in cases {
            assert_eq!(refusal(value.clone()).field, field, "{value}");
        }
    }

    #[test]
    fn a_daily_schedule_keeps_its_wall_clock_time() {
        assert_eq!(
            schedule(json!({ "schedule": { "kind": "daily", "at": "15:30" } })),
            IntervalSchedule::Daily {
                hour: 15,
                minute: 30
            }
        );
        assert_eq!(
            schedule(json!({ "schedule": { "kind": "daily", "at": "00:00" } })),
            IntervalSchedule::Daily { hour: 0, minute: 0 }
        );
        assert_eq!(
            schedule(json!({ "schedule": { "kind": "daily", "at": "23:59" } })),
            IntervalSchedule::Daily {
                hour: 23,
                minute: 59
            }
        );
    }

    #[test]
    fn jitter_is_bounded_and_optional() {
        let legacy = config(json!({ "intervalSeconds": 60 }));
        assert_eq!(jitter_seconds(&legacy).expect("no jitter"), 0);
        assert_eq!(
            jitter_seconds(&config(json!({ "jitterSeconds": 30 }))).expect("bounded jitter"),
            30
        );
        assert_eq!(
            jitter_seconds(&config(json!({ "jitterSeconds": 31 })))
                .expect_err("over the bound")
                .field,
            "config.jitterSeconds"
        );
        assert_eq!(
            jitter_seconds(&config(json!({ "jitterSeconds": "5" })))
                .expect_err("a string is not a jitter")
                .field,
            "config.jitterSeconds"
        );
    }

    #[test]
    fn normalization_writes_one_shape_in_the_largest_unit() {
        assert_eq!(
            normalize_interval_config(
                IntervalSchedule::Every {
                    period_millis: 900_000
                },
                0
            ),
            json!({
                "schedule": { "kind": "every", "value": 15, "unit": "minutes" },
                "jitterSeconds": 0
            })
        );
        assert_eq!(
            normalize_interval_config(
                IntervalSchedule::Every {
                    period_millis: 45_000
                },
                5
            ),
            json!({
                "schedule": { "kind": "every", "value": 45, "unit": "seconds" },
                "jitterSeconds": 5
            })
        );
        assert_eq!(
            normalize_interval_config(
                IntervalSchedule::Every {
                    period_millis: 604_800_000
                },
                0
            ),
            json!({
                "schedule": { "kind": "every", "value": 7, "unit": "days" },
                "jitterSeconds": 0
            })
        );
        assert_eq!(
            normalize_interval_config(IntervalSchedule::Daily { hour: 9, minute: 5 }, 0),
            json!({
                "schedule": { "kind": "daily", "at": "09:05" },
                "jitterSeconds": 0
            })
        );
        // A normalized config parses back to the same schedule.
        let normalized = normalize_interval_config(
            IntervalSchedule::Every {
                period_millis: 90_000,
            },
            30,
        );
        assert_eq!(
            interval_schedule(normalized.as_object().expect("an object")).expect("round trip"),
            IntervalSchedule::Every {
                period_millis: 90_000
            }
        );
    }
}
