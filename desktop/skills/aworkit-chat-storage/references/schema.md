# Aworkit chat history schema

The canonical chat history database (`history/aworkit.sqlite3`) as this build
creates it: SQLite `user_version` 7, WAL journal, foreign keys on, every table
`STRICT`.

The table list below is the authority the drift check compares against the real
database this build creates - when a table or column is added, renamed or
removed, this file must change with it.

| table | columns |
| --- | --- |
| `chat_streams` | `chat_id`, `branch_id`, `run_id`, `head_sequence`, `aggregate_version`, `mode` |
| `semantic_events` | `event_id`, `chat_id`, `branch_id`, `sequence`, `schema_version`, `kind`, `payload` |
| `attempts` | `attempt_id`, `chat_id`, `branch_id`, `operation_id`, `ordinal`, `outcome_class` |
| `checkpoints` | `chat_id`, `branch_id`, `committed_sequence`, `reducer_version`, `state_hash`, `frozen_snapshot_ref` |
| `deduplication` | `key_type`, `key`, `request_hash`, `chat_id`, `branch_id`, `receipt` |
| `delivery_outbox` | `outbox_id`, `chat_id`, `branch_id`, `commit_sequence`, `delivery_cursor`, `destination`, `schema_version`, `payload`, `payload_hash`, `delivered` |
| `prepared_artifacts` | `token_id`, `artifact_id`, `content_hash`, `byte_size`, `media_type`, `logical_name`, `staging_generation`, `prepared_at_epoch_ms`, `finalized_event_id` |
| `artifacts` | `artifact_id`, `content_hash`, `byte_size`, `media_type`, `logical_name`, `created_generation`, `created_at_epoch_ms`, `retention_class`, `availability` |
| `artifact_references` | `artifact_id`, `origin_event_id` |
| `resident_queue` | `item_id`, `chat_id`, `branch_id`, `source_id`, `origin`, `group_key`, `prompt`, `payload`, `status`, `superseded_by`, `prompt_id`, `idempotency_key`, `callback_url`, `created_at_epoch_ms`, `started_at_epoch_ms`, `finished_at_epoch_ms`, `result_text`, `result_sequence_start`, `result_sequence_end`, `error` |
| `resident_sources` | `source_id`, `chat_id`, `branch_id`, `kind`, `enabled`, `config`, `prompt`, `next_due_at_epoch_ms`, `last_fired_at_epoch_ms`, `created_at_epoch_ms` |
| `resident_usage` | `chat_id`, `branch_id`, `local_day`, `model_micros`, `tool_micros`, `passes` |
| `residents` | `chat_id`, `branch_id`, `title`, `workflow_id`, `project_id`, `state`, `pause_reason`, `pause_detail`, `provider_failure_streak`, `daily_budget_micros`, `provider_retry_limit`, `created_at_epoch_ms`, `updated_at_epoch_ms`, `last_pass_started_at_epoch_ms`, `last_pass_finished_at_epoch_ms`, `last_pass_outcome`, `usage_cursor_sequence`, `budget_warning_day`, `unpriced_usage`, `prompt`, `telegram_credential_ref`, `telegram_bot_username`, `telegram_chat_id`, `telegram_paired_user_id`, `telegram_enabled` |
| `telegram_delivery` | `delivery_id`, `bot_key`, `chat_id`, `text`, `attempts`, `next_attempt_at_epoch_ms`, `created_at_epoch_ms`, `state`, `last_error` |
| `telegram_poll_state` | `bot_key`, `next_offset`, `last_error`, `updated_at_epoch_ms` |
| `store_state` | `key`, `value` |

## Keys, indexes and constraints

- `chat_streams` primary key `(chat_id, branch_id)`; `semantic_events` unique
  `(chat_id, branch_id, sequence)`; `attempts` unique
  `(chat_id, branch_id, operation_id, ordinal)`; `checkpoints` primary key
  `(chat_id, branch_id, committed_sequence)`; `deduplication` primary key
  `(key_type, key)`; `artifact_references` primary key
  `(artifact_id, origin_event_id)`.
- `residents` primary key `(chat_id, branch_id)`; `resident_sources` primary key
  `source_id`; `resident_queue` primary key `item_id` with unique
  `(chat_id, prompt_id)` and `(chat_id, idempotency_key)`; `resident_usage`
  primary key `(chat_id, branch_id, local_day)`.
- `residents.usage_cursor_sequence` is the highest committed `semantic_events`
  sequence already priced into `resident_usage`; the v4 to v5 upgrade adds it
  with an idempotent `ALTER` and backfills an existing Resident to its current
  stream head so nothing already ran is priced retroactively.
  `budget_warning_day` records the local day whose 80% warning was appended and
  `unpriced_usage` is 0/1 for "today's usage named a model with no complete
  price pair". Both are cleared when the local day changes.
- `chat_streams.mode` is `chat` or `resident`. A Resident is an ordinary stream
  whose conversation still lives in `semantic_events`; the resident tables hold
  only the operational state around it. SQLite cannot add a CHECK to the
  existing column, so the value is validated in code.
- `chat_streams`, `semantic_events`, `attempts`, `checkpoints`,
  `delivery_outbox`, `residents`, `resident_sources` and `resident_queue`
  reference `chat_streams(chat_id, branch_id)`, so a stream cannot be deleted
  while its events or Resident rows exist. `resident_usage` is keyed the same
  way without a foreign key.
- Indexes: `delivery_outbox_cursor` (unique on `delivery_cursor`),
  `delivery_outbox_pending` (`delivered`, `delivery_cursor`),
  `semantic_events_stream` (`chat_id`, `branch_id`, `sequence`),
  `semantic_events_kind` (`chat_id`, `branch_id`, `kind`, `sequence`),
  `semantic_events_span_lookup` on `json_extract(payload, '$.spanId')` for
  `span.*` rows, `prepared_artifacts_age`
  (`finalized_event_id`, `prepared_at_epoch_ms`), `resident_queue_pending`
  (`chat_id`, `status`, `created_at_epoch_ms`), `resident_queue_group`
  (`chat_id`, `branch_id`, `group_key`, `status` where `group_key` is not null)
  and `resident_sources_owner` (`chat_id`, `branch_id`).

## Disposable projection database

A separate, rebuildable `projection.sqlite` holds `chat_projection`,
`timeline_projection`, `evidence_projection`, `artifact_projection`,
`projection_state`, `projection_cursor` and `projection_health`, plus the FTS5
table `search_projection` (with SQLite's own shadow tables). None of it is
canonical: Aworkit rebuilds it from `semantic_events`, and storage maintenance
treats the file as disposable rather than quarantining it when it is corrupt.
