# Workflow node catalog

Every node type this build executes, with the configuration keys the executable
catalog accepts. "Required" keys must be present; the rest may be omitted. A
type with neither column filled must have an empty (or absent) `configuration`.

The table below is the authority the drift check compares against the code -
when a node type or key is added or removed, this file must change with it.

| node type | required configuration | optional configuration |
| --- | --- | --- |
| `input` | — | — |
| `loop` | `exitCondition` | `maximumIterations` |
| `agent` | `modelTierId`, `toolIds` | `instructions`, `reasoningEffort`, `enableThinking`, `freshContext`, `outputContract`, `compaction`, `timeoutSeconds` |
| `model_call` | `modelTierId` | `instructions`, `maximumTokens`, `outputContract`, `reasoningEffort`, `enableThinking`, `freshContext` |
| `tool` | `toolId` | `parameters` |
| `external_agent` | `toolId` | `instructions`, `model`, `reasoningEffort` |
| `condition` | `predicate` | — |
| `parallel` | — | — |
| `approval` | — | `title`, `message` |
| `output` | — | — |
| `wait` | — | — |
| `completion` | — | — |

## Key details

| key | accepted value |
| --- | --- |
| `modelTierId` (`agent`, `model_call`) | `tier:<name>`, a model tier configured in Settings |
| `toolIds` (`agent`) | array of unique binding ids: `tool.<name>`, `comfyui.<tool id>` or `mcp:<server>` |
| `toolId` (`tool`, `external_agent`) | one binding id; on `external_agent` it must be an installed delegation tool, and on `tool` it may not be an automatic-context plugin (those belong on Agent nodes) |
| `instructions` | non-empty text, at most 64 KiB |
| `reasoningEffort` | `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`, or null to inherit |
| `enableThinking` | boolean, or null to inherit |
| `maximumTokens` (`model_call`) | integer 1..=8192 |
| `outputContract` (`model_call`) | `plan`, or a bounded `json_schema` contract object `{ "kind": "json_schema", "name": text, "schema": object }` |
| `outputContract` (`agent`) | optional bounded `json_schema` contract object for the final assistant answer (the `plan` contract belongs to `model_call`) |
| `freshContext` (`model_call`, `agent`) | strict boolean, default `false`; when `true` the node runs isolated from Chat transcript, history, project context, steering and ambient images, receiving only its own instructions/contract/tool notices, declared tools, and the explicit upstream payload (including explicitly referenced `ImageAttachmentV1` objects under `images`, `image` or `attachments`) |
| `parameters` (`tool`) | JSON object passed to the tool |
| `timeoutSeconds` (`agent`) | legacy: integer 30..=3600 when present; the value is ignored |
| `title`, `message` (`approval`) | text, at most 4 KiB and 16 KiB |
| `exitCondition` (`loop`) | predicate object (see below) |
| `maximumIterations` (`loop`) | positive integer; omit it for a loop that repeats until its exit condition holds |
| `compaction` (`agent`) | object with `auto` (boolean), `pruneToolResults` (boolean), `thresholdChars` (1..=4 MiB), `headChars`/`tailChars` (0..=1 MiB) |
| `predicate` (`condition`) | predicate object (see below) |

`reasoningEffort` and `enableThinking` reach any model tier. An OpenAI-compatible or Xiaomi MiMo
tier sends them as `reasoning_effort` and `chat_template_kwargs`; a Gemini tier translates them into
`generationConfig.thinkingConfig`, using `thinkingLevel` on Gemini 3 and later and `thinkingBudget`
on earlier models. A tier whose adapter has no consumer for them still runs: the pass drops the
control and reports a capability warning, so the saved node keeps the setting for a tier that can
honour it.

## Output contracts

A `model_call` may declare `outputContract: "plan"` or a bounded `json_schema`
contract object `{ "kind": "json_schema", "name": string, "schema": object }`;
an `agent` may declare the same `json_schema` object as its final-answer
contract. The contract name is at most 128 bytes and the serialized schema at
most 16 KiB. The JSON Schema subset supports only:

`type` (string or array of type names), `properties`, `required`,
`additionalProperties` (boolean or schema), `items`, `minItems`, `maxItems`,
`enum`, `const`, `minimum`, `maximum`, `exclusiveMinimum`, `exclusiveMaximum`,
`minLength`, `maxLength`.

Remote references and unsupported keywords are rejected at save/validation.

The model is asked for one JSON value matching the named schema; Markdown JSON
fences are stripped. Invalid output gets up to two bounded repair attempts with
the concrete validation errors as feedback, then the node fails structurally
naming the contract and errors. Only validated JSON passes downstream; parsed
object fields (for example `overallScore`, `hardVetoes`) are addressable by
condition and loop predicates. An `agent` contract validates its final answer
the same way while keeping tool use and approvals intact.

## Predicates

A predicate is `{"kind": ...}` where `kind` is one of:

| kind | fields |
| --- | --- |
| `always` | — |
| `exists` | `path` |
| `eq`, `neq`, `ne` | `path`, `value` |
| `gt`, `gte`, `lt`, `lte` | `path`, numeric `value` |
| `length_eq`, `length_gte`, `length_lte` | `path`, non-negative integer `value` over an array |
| `and`, `all`, `or`, `any` | `operands`: 1..=8 predicates |
| `not` | `operand`: one predicate |

Predicates may nest at most 4 levels.

`eq`, `neq` and `ne` compare the value exactly, with one exception: two strings
compare with surrounding whitespace ignored. A `model_call` answer is trimmed
before it reaches the graph, and a condition still matches when a provider pads
its answer (`"\n\nSIMPLE"` equals `"SIMPLE"`). Text never equals a number, a
structured value or null.

Numeric comparisons are strict: both `value` and the resolved path value must be
JSON numbers; strings are never coerced, and a missing or non-numeric path value
fails deterministically with a descriptive predicate error. Length comparisons
require the resolved path to be a JSON array and `value` to be a non-negative
integer, failing deterministically otherwise.

## Routes

| route | used by |
| --- | --- |
| `true`, `false` | `condition` node's two outgoing transitions |
| `body`, `exit`, `fallback` | the three routes out of a `loop` header |
| `feedback` | the one edge that closes a loop's region |

## Bundled templates

`Simple`, `Standard`, `Planer` are seeded on a fresh profile;
`Blank`, `Triage Router`, `Evidence Brief`, `Iterative Planning` and
`Delegated Code Review` ship as templates.
