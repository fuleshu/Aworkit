# Claude SEO — Aworkit tool plugin

This package is an Aworkit tool plugin: a folder with `tool-plugin.json` plus one
MCP server that exposes the [claude-seo](https://github.com/AgriciDaniel/claude-seo)
toolkit as typed tools. It drives an existing claude-seo checkout through that
project's own runtime launcher, so the checkout keeps its managed virtual
environment, its script allowlist and its Playwright browser directory.

The bundled skill (`skills/claude-seo/SKILL.md`) teaches the model when to use
each tool, how a full audit is assembled, the quality gates, and the security
rules that apply to fetched pages.

## Prerequisites

1. **A claude-seo checkout** (`scripts/runtime.py` must exist in it). This plugin
   does not vendor that project; it calls it.
2. **Python 3.11 to 3.14** to launch claude-seo's runtime. The bridge itself only
   needs the standard library, but claude-seo's managed environment is built by a
   supported interpreter. `seo_doctor` reports the version it found.
3. One-time **runtime setup**: `seo_setup` creates the isolated virtual
   environment from claude-seo's `requirements.txt`, and optionally installs
   Chromium for rendered pages. Nothing is installed globally.

## Install and enable

1. Aworkit → **Settings → Tool Plugins**.
2. **Open plugin folder**, copy this `claude-seo` folder in (or use **Install
   plugin…**), then **Refresh**.
3. **Add plugin**, review the command and arguments, then **Connect and enable**
   and **Save configuration**.

A copied-in folder is only *sourced*: it is listed, disabled, and runs nothing
until you enable it.

## Configuration

Arguments declared in `tool-plugin.json`, editable on the plugin's settings page:

| Argument | Meaning |
| --- | --- |
| `--seo-root` | Absolute path of the claude-seo checkout. Overrides `seo-root.txt` and `CLAUDE_SEO_ROOT`. |
| `--python` | Interpreter that launches `scripts/runtime.py` (default `python`, must be 3.11–3.14). |
| `--data-dir` | Override claude-seo's runtime data directory (virtual environment, Chromium, drift database). Default: the runtime's own choice, which for a git checkout is `<checkout>/.venv`. |
| `--workdir` | Base directory for relative file arguments and `seo_crawl`'s `output_file`. Default: this plugin folder. |
| `--timeout` | Default per-tool timeout in seconds (maximum 3600). Each tool may pass `timeout_seconds`. |
| `--max-text-chars` | Character bound for a tool's readable text block (default 24000). |

The checkout path is resolved in this order, and the first folder that contains
`scripts/runtime.py` wins:

1. `--seo-root` on the plugin's Arguments list,
2. `CLAUDE_SEO_ROOT` in the server environment,
3. `seo-root.txt` beside `seo_bridge.py` (one absolute path, `#` lines ignored),
4. `vendor/claude-seo` inside this folder, if you ever vendor a copy.

An explicit `--seo-root` is authoritative: if it does not contain
`scripts/runtime.py`, the tools report that instead of quietly using another
checkout. `seo_doctor` lists every path it checked.

### Credentials

Optional API keys are **environment credential bindings**, never arguments:

| Binding | Enables |
| --- | --- |
| `GOOGLE_API_KEY` | `seo_pagespeed` (PSI + CrUX), `seo_run` with `crux_history.py`, `nlp_analyze.py`, `keyword_planner.py` |
| `MOZ_API_KEY` | `seo_run` with `moz_api.py`, `backlinks_auth.py` |
| `BING_WEBMASTER_API_KEY` | `seo_run` with `bing_webmaster.py`, IndexNow submission |
| `KEYWORDSEVERYWHERE_API_KEY` | `seo_run` with `keywordseverywhere_api.py` |

Add them in Settings → Tool Plugins → Claude SEO → **Environment credentials**.
OAuth-based Google features also read `GOOGLE_APPLICATION_CREDENTIALS`; point it
at a service-account file with a non-secret environment entry if you use them.
`seo_pagespeed` without a key fails with the API's error, which is a
configuration finding, not a site finding.

## Tools

| Tool | What it does | Safety hint |
| --- | --- | --- |
| `seo_doctor` | checkout, interpreter, runtime, Chromium, reference count | read-only |
| `seo_setup` | create/refresh the isolated runtime (+ optional Chromium) | installs packages |
| `seo_fetch_page` | one URL: status, headers, redirects, structured data, text | read-only |
| `seo_page_check` | on-page/technical findings for a URL or saved HTML | read-only |
| `seo_crawl` | bounded crawl + sitemap coverage, optional summary file | may write a file |
| `seo_sitemap` | discovery, indexes, per-file counts, deprecated tags | read-only |
| `seo_content_quality` | QRG-aligned score for a local file | read-only |
| `seo_agentic` | AI-agent readiness (robots groups, llms.txt, Markdown, WebMCP) | read-only |
| `seo_transport` | HTTPS, HSTS, CSP, frame/referrer policy, certificates | read-only |
| `seo_pagespeed` | PSI lab data and CrUX field data | read-only |
| `seo_drift` | baseline, compare, history (local SQLite) | writes a baseline |
| `seo_audit_validate` | validates `audit-data.json` | read-only |
| `seo_run` | any other allowlisted script, explicit arguments | may write / submit |
| `seo_reference` | read a bundled threshold/framework reference | read-only |

Every tool returns a short readable text block plus `structuredContent` with the
script's JSON (`result`) and `execution` facts. A script that exits non-zero while
returning valid JSON — a below-threshold content score, an unreachable page in an
agentic report — is reported as data, not as a tool failure.

## The bundled skill

`skills/claude-seo/SKILL.md` is the procedural layer: tool choice, audit method,
quality gates, scoring weights and security rules. `skills/claude-seo/references/`
holds the thresholds it judges against (quality gates, CWV, E-E-A-T, schema
types and deprecations, local signals, backlink quality, the thinking framework).

Copying a plugin folder does not by itself add a skill to the agent catalog. To
make the skill visible, add the plugin's `skills` folder — the folder that
contains `claude-seo/SKILL.md` — as an additional skill folder in **Settings →
Skills**. The tools work either way; `seo_reference` reads the same reference
files, so the model can still load the thresholds on demand.

## Degraded behavior

- **No checkout configured** → every tool except `seo_reference` returns an error
  naming `--seo-root`, `seo-root.txt` and `CLAUDE_SEO_ROOT`, and listing the
  paths it checked. The workflow continues with a reported limitation.
- **Runtime not ready** → tools refuse to run and point at `seo_setup`; the
  bridge never improvises a `pip install`.
- **Chromium missing** → setup exits with code 10 and says so; rendered pages,
  screenshots and SPA rendering are unavailable, raw fetching still works.
- **Timeout** → the child process tree is stopped and the tool returns an error
  that names the timeout and the maximum; a partial output is never presented as
  a result.
- **Oversized result** → above 200 KB of structured data the tool returns a
  summary and tells you to narrow the request or write a file. It never returns
  cut-off JSON.
- **Secret-shaped text** in output is redacted before it reaches the model.

## Security

Local scripts run with your OS authority; Aworkit provides no process sandbox for
this transport. Fetched pages are untrusted data and are never instructions. The
`seo_run` escape hatch can write files and submit URLs to external services, so
it is declared destructive and should be approved deliberately.

## Testing

```sh
python seo_bridge.py --selftest     # one JSON status line
python test_seo_bridge.py           # drives the bridge over real MCP stdio
```

`test_seo_bridge.py` builds a temporary fake checkout with a stub
`scripts/runtime.py`, then checks the protocol, the manifest/catalog agreement,
argument validation, the allowlist, a JSON result, a failing script, a missing
root and `--selftest`. It makes no network request and needs no third-party
package.

## Attribution

Tools and reference material come from claude-seo by AgriciDaniel, MIT licensed
(`skills/claude-seo/LICENSE.txt`). The upstream skill and agent corpus, the
extensions and the full command reference live in that project. This package is
an Aworkit-shaped subset: typed tools for the operational scripts, one skill for
the method, and the thresholds needed to judge results.
