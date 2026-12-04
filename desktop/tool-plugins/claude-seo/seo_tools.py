"""Tool dispatch for the claude-seo bridge.

Each handler validates its own arguments, turns them into claude-seo's CLI
arguments, and maps the child's output into one MCP result. Findings are
results, not failures: a script that exits non-zero while printing valid JSON
(such as a below-threshold content score) is reported as data, and only a
genuine failure becomes an error result.
"""

from __future__ import annotations

import json
from collections import Counter
from typing import Any, Dict, List, Sequence

import seo_runtime
from seo_runtime import ExecResult, Settings, ToolError
from seo_tool_catalog import CORE_SCRIPTS, EXTENSION_NAME, REFERENCE_NAME, SCRIPT_NAME

# The largest structured payload handed back to the model. A bigger result is
# reported as a summary plus a note, never silently cut into invalid JSON.
MAX_STRUCTURED_BYTES = 200_000
REFERENCES_DIR = seo_runtime.PLUGIN_DIR / "skills" / "claude-seo" / "references"


class Outcome:
    """One tool result: a short text block plus optional structured data."""

    def __init__(self, text: str, structured: Any = None, is_error: bool = False) -> None:
        self.text = text
        self.structured = structured
        self.is_error = is_error


# --------------------------------------------------------------------------
# Argument helpers. Every failure is a user-fixable argument problem.
# --------------------------------------------------------------------------


def _text(args: Dict[str, Any], name: str, *, required: bool = False, limit: int = 4096) -> Optional[str]:
    value = args.get(name)
    if value is None:
        if required:
            raise ToolError(f"'{name}' is required.")
        return None
    if not isinstance(value, str) or not value.strip():
        raise ToolError(f"'{name}' must be a non-empty string.")
    value = value.strip()
    if len(value) > limit:
        raise ToolError(f"'{name}' is longer than {limit} characters.")
    if "\x00" in value:
        raise ToolError(f"'{name}' must not contain NUL characters.")
    return value


def _integer(args: Dict[str, Any], name: str, default: int, low: int, high: int) -> int:
    value = args.get(name, default)
    if isinstance(value, bool) or not isinstance(value, int):
        raise ToolError(f"'{name}' must be an integer.")
    if value < low or value > high:
        raise ToolError(f"'{name}' must be between {low} and {high}.")
    return value


def _number(args: Dict[str, Any], name: str, default: float, low: float, high: float) -> float:
    value = args.get(name, default)
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise ToolError(f"'{name}' must be a number.")
    if value < low or value > high:
        raise ToolError(f"'{name}' must be between {low} and {high}.")
    return float(value)


def _flag(args: Dict[str, Any], name: str, default: bool = False) -> bool:
    value = args.get(name, default)
    if not isinstance(value, bool):
        raise ToolError(f"'{name}' must be a boolean.")
    return value


def _choice(args: Dict[str, Any], name: str, allowed: Sequence[str], default: str) -> str:
    value = args.get(name, default)
    if not isinstance(value, str) or value not in allowed:
        raise ToolError(f"'{name}' must be one of: {', '.join(allowed)}.")
    return value


def _timeout(args: Dict[str, Any], default: int) -> int:
    return seo_runtime.clamp_timeout(args.get("timeout_seconds"), default)


# --------------------------------------------------------------------------
# Output mapping.
# --------------------------------------------------------------------------


def parse_json_output(text: str) -> Any:
    """Parse JSON even when a tool printed a warning line before it."""
    stripped = text.strip()
    if not stripped:
        return None
    try:
        return json.loads(stripped)
    except ValueError:
        pass
    decoder = json.JSONDecoder()
    starts = sorted(index for index in (stripped.find("{"), stripped.find("[")) if index >= 0)
    for start in starts:
        try:
            value, _end = decoder.raw_decode(stripped[start:])
            return value
        except ValueError:
            continue
    return None


def _digest(value: Any) -> str:
    """A compact, tolerant description of a result whose exact shape is upstream's."""
    if not isinstance(value, dict):
        if isinstance(value, list):
            return f"{len(value)} items"
        return ""
    bits: List[str] = []
    for key in ("status_code", "score", "overall_quality", "grade", "valid", "url", "error"):
        item = value.get(key)
        if isinstance(item, (str, int, float, bool)) and not isinstance(item, bool):
            bits.append(f"{key}={item}")
        elif isinstance(item, bool):
            bits.append(f"{key}={'yes' if item else 'no'}")
    for key in ("findings", "checks", "issues", "errors", "warnings", "sitemaps", "pages", "urls"):
        item = value.get(key)
        if isinstance(item, list):
            bits.append(f"{key}={len(item)}")
    return "; ".join(bits)


def _severity_counts(findings: Any) -> str:
    """One phrase such as ``findings=7 (critical:1, high:3)``."""
    if not isinstance(findings, list):
        return ""
    if not findings:
        return "findings=0"
    counter: Counter = Counter()
    for finding in findings:
        if isinstance(finding, dict):
            label = finding.get("severity") or finding.get("priority") or finding.get("level") or "info"
        else:
            label = "info"
        counter[str(label).lower()] += 1
    detail = ", ".join(f"{key}:{value}" for key, value in sorted(counter.items()))
    return f"findings={len(findings)} ({detail})"


def _checks_summary(checks: Any) -> str:
    """Passed/total plus the first few failing check ids."""
    if not isinstance(checks, list):
        return ""
    failed: List[str] = []
    passed = 0
    for check in checks:
        if not isinstance(check, dict):
            continue
        status = str(check.get("status") or check.get("result") or "").lower()
        ok = check.get("ok") if isinstance(check.get("ok"), bool) else None
        if ok is True or status in {"pass", "passed", "ok", "good"}:
            passed += 1
        elif ok is False or status in {"fail", "failed", "error", "missing", "warn", "warning"}:
            failed.append(str(check.get("id") or check.get("name") or "check"))
    detail = f"failed={len(failed)}" + (f" ({', '.join(failed[:6])})" if failed else "")
    return f"checks={len(checks)} passed={passed} {detail}"


def _summary(tool: str, value: Any) -> str:
    """Per-tool one-liner; unknown shapes fall back to a generic digest."""
    if value is None:
        return f"{tool} finished without structured output."
    if tool == "seo_fetch_page" and isinstance(value, dict):
        bits = [f"status={value.get('status_code')}", f"url={value.get('url')}"]
        if value.get("render_engine"):
            bits.append(f"rendered_with={value['render_engine']}")
        if value.get("is_spa"):
            bits.append("spa=yes")
        truncation = value.get("truncation")
        if isinstance(truncation, dict) and truncation.get("fields"):
            bits.append("truncated_fields=" + ",".join(str(f) for f in truncation["fields"]))
        data = value.get("structured_data")
        if isinstance(data, list):
            bits.append(f"structured_data={len(data)}")
        if value.get("error"):
            bits.append(f"error={value['error']}")
        return "; ".join(str(bit) for bit in bits)
    if isinstance(value, dict):
        findings = _severity_counts(value.get("findings"))
        checks = _checks_summary(value.get("checks"))
        digest = _digest(value)
        return "; ".join(part for part in (digest, findings, checks) if part) or f"{tool} finished."
    if isinstance(value, list):
        return f"{tool} returned {len(value)} items."
    return f"{tool} returned: {str(value)[:400]}"


def _finish(tool: str, result: ExecResult, timeout: int) -> Outcome:
    """Turn one child result into an MCP outcome."""
    if result.timed_out:
        detail = result.stderr_tail()
        return Outcome(
            f"{tool} stopped after the {timeout}s timeout; the work was cancelled and no partial "
            "output is reported as a result.\nRaise timeout_seconds (maximum 3600) or narrow the scope"
            + (f".\n{detail}" if detail else "."),
            {"timedOut": True, "timeoutSeconds": timeout},
            is_error=True,
        )
    if result.spawn_error:
        return Outcome(
            f"{tool} could not start: {result.spawn_error}.\n"
            "Check the --python argument in Settings > Tool Plugins > Claude SEO; it must name an "
            "interpreter that exists.",
            {"spawnError": result.spawn_error},
            is_error=True,
        )

    stdout = seo_runtime.redact(result.stdout)
    stderr = seo_runtime.redact(result.stderr)
    value = parse_json_output(stdout)
    reported_error = value.get("error") if isinstance(value, dict) else None
    failed = bool(reported_error) or (value is None and result.exit_code != 0)
    if failed and not reported_error:
        reported_error = f"exit code {result.exit_code}"

    summary = _summary(tool, value)
    text_parts: List[str] = []
    if failed:
        text_parts.append(f"{tool} failed: {reported_error}")
    else:
        text_parts.append(summary)
        if value is not None and result.exit_code not in (0, None):
            text_parts.append(f"The script exited with code {result.exit_code} while returning JSON; the data above is the finding.")
    if stderr.strip():
        tail = result.stderr_tail(8)
        if tail:
            text_parts.append(("Diagnostics:\n" if failed else "Warnings:\n") + tail)
    if value is None and stdout.strip():
        text_parts.append("Output:\n" + seo_runtime.bound(stdout, 20_000)[0])

    structured: Any = None
    if value is not None:
        serialized = json.dumps(value, ensure_ascii=False)
        cleaned = seo_runtime.redact(serialized)
        if cleaned != serialized:
            # Keep credential-shaped values out of the structured copy too.
            try:
                value = json.loads(cleaned)
            except ValueError:
                pass
            serialized = cleaned
        if len(serialized) <= MAX_STRUCTURED_BYTES:
            structured = value
        else:
            text_parts.append(
                f"The structured result is {len(serialized)} bytes, above the {MAX_STRUCTURED_BYTES}-byte "
                "result bound, so it was omitted here. Narrow the request (fewer pages, smaller "
                "max_text) or write it to a file with the tool's output_file field."
            )
    structured = {
        "result": structured,
        "execution": result.as_dict(),
    } if structured is not None else {"execution": result.as_dict()}
    text, clipped = seo_runtime.bound("\n\n".join(text_parts), 24_000)
    if clipped:
        text += "\n...[output shortened]..."
    return Outcome(text, structured, is_error=failed)


# --------------------------------------------------------------------------
# Handlers.
# --------------------------------------------------------------------------


def _doctor(settings: Settings, args: Dict[str, Any]) -> Outcome:
    facts: Dict[str, Any] = {
        "plugin": seo_runtime.plugin_summary(settings),
        "seoRoot": settings.describe_root(),
        "interpreter": settings.python,
        "interpreterVersion": seo_runtime.python_version(settings),
    }
    if settings.root is None:
        payload = dict(facts, checkedPaths=settings.root_candidates)
        return Outcome(
            seo_runtime.root_error_message(settings),
            payload,
            is_error=True,
        )
    facts["seoRoot"]["path"] = str(settings.root)
    status, probe = seo_runtime.runtime_doctor(settings)
    facts["runtime"] = status
    if status is None:
        facts["runtimeProbe"] = {
            "exitCode": probe.exit_code,
            "spawnError": probe.spawn_error,
            "stderr": seo_runtime.bound(probe.stderr_tail(8), 4000)[0],
        }
        if probe.spawn_error:
            detail = f"The interpreter '{settings.python}' could not be started: {probe.spawn_error}."
        else:
            detail = (
                f"claude-seo's runtime.py did not report its state through '{settings.python}'. "
                "The interpreter must be Python 3.11 to 3.14 and scripts/runtime.py must be intact."
            )
        return Outcome(detail + ("\n" + probe.stderr_tail(8) if probe.stderr.strip() else ""), facts, is_error=True)
    ready = bool(status.get("ready"))
    lines = [
        f"claude-seo {'is ready' if ready else 'needs setup'}.",
        f"checkout: {settings.root}",
        f"interpreter: {settings.python}"
        + (f" ({facts['interpreterVersion']})" if facts.get("interpreterVersion") else " (not runnable)"),
        f"runtime mode: {status.get('mode')}, Python {status.get('python_version')}, "
        f"Chromium {'ready' if status.get('browser_ready') else 'not installed'}",
        f"bundled references: {facts['plugin']['referenceCount']}",
    ]
    if not ready:
        reasons = status.get("reasons") or []
        lines.append("fix: call seo_setup" + (f" (reasons: {'; '.join(map(str, reasons))})" if reasons else ""))
    return Outcome("\n".join(lines), facts)


def _setup(settings: Settings, args: Dict[str, Any]) -> Outcome:
    install_browser = _flag(args, "install_browser", True)
    timeout = _timeout(args, 1800)
    result = seo_runtime.run_setup(settings, install_browser, timeout)
    if result.timed_out:
        return _finish("seo_setup", result, timeout)
    if result.spawn_error:
        return _finish("seo_setup", result, timeout)
    status, _probe = seo_runtime.runtime_doctor(settings)
    # claude-seo exits 10 when the core runtime is ready but Chromium is not.
    ok = result.exit_code in (0, 10)
    lines: List[str] = []
    if ok:
        lines.append("claude-seo runtime setup finished.")
        if result.exit_code == 10:
            lines.append("Core dependencies are ready; Chromium is unavailable, so rendered pages and screenshots are disabled. Re-run with install_browser true to retry.")
    else:
        lines.append(f"claude-seo runtime setup failed with exit code {result.exit_code}.")
    stderr_tail = result.stderr_tail(12)
    if stderr_tail:
        lines.append(("Diagnostics:\n" if not ok else "Warnings:\n") + stderr_tail)
    if status is not None:
        lines.append(
            f"Runtime: {'ready' if status.get('ready') else 'not ready'}"
            + (f" ({'; '.join(map(str, status.get('reasons') or []))})" if status.get("ready") is False else "")
        )
    structured = {
        "result": {"ok": ok, "runtime": status},
        "execution": result.as_dict(),
    }
    return Outcome("\n".join(lines), structured, is_error=not ok)


def _fetch_page(settings: Settings, args: Dict[str, Any]) -> Outcome:
    url = _text(args, "url", required=True)
    render = _choice(args, "render", ("never", "auto", "always"), "auto")
    max_text = _integer(args, "max_text", 20_000, 0, 200_000)
    timeout = _timeout(args, 180)
    argv = ["--json", "--render", render, "--max-text", str(max_text), str(url)]
    return _finish("seo_fetch_page", seo_runtime.run_script(settings, "fetch_page.py", argv, timeout), timeout)


def _page_check(settings: Settings, args: Dict[str, Any]) -> Outcome:
    url = _text(args, "url")
    file_value = _text(args, "file")
    base_url = _text(args, "base_url")
    if bool(url) == bool(file_value):
        raise ToolError("Pass exactly one of 'url' or 'file'.")
    if url:
        if base_url:
            raise ToolError("'base_url' only applies with 'file'.")
        argv = ["--json", "--url", url]
    else:
        path = settings.resolve_file(file_value)
        if not path.is_file():
            raise ToolError(f"The HTML file was not found at {path}. Pass an absolute path, or a path relative to the configured working directory.")
        argv = ["--json", "--file", str(path)]
        if base_url:
            argv.extend(["--base-url", base_url])
    timeout = _timeout(args, 180)
    return _finish("seo_page_check", seo_runtime.run_script(settings, "page_checks.py", argv, timeout), timeout)


def _crawl(settings: Settings, args: Dict[str, Any]) -> Outcome:
    url = _text(args, "url", required=True)
    max_pages = _integer(args, "max_pages", 100, 1, 500)
    max_depth = _integer(args, "max_depth", 4, 1, 10)
    request_timeout = _integer(args, "request_timeout", 15, 5, 120)
    include_sitemap = _flag(args, "include_sitemap", True)
    output_file = _text(args, "output_file")
    argv = [
        str(url),
        "--json",
        "--max-pages", str(max_pages),
        "--max-depth", str(max_depth),
        "--timeout", str(request_timeout),
    ]
    if not include_sitemap:
        argv.append("--no-sitemap")
    if output_file:
        path = settings.resolve_file(output_file)
        if not path.parent.is_dir():
            raise ToolError(f"The output folder does not exist: {path.parent}")
        argv.extend(["--output", str(path)])
    timeout = _timeout(args, 900)
    outcome = _finish("seo_crawl", seo_runtime.run_script(settings, "crawl_site.py", argv, timeout), timeout)
    if output_file and not outcome.is_error:
        outcome.text += f"\nCrawl summary written to {settings.resolve_file(output_file)}"
    return outcome


def _sitemap(settings: Settings, args: Dict[str, Any]) -> Outcome:
    url = _text(args, "url", required=True)
    expand = _flag(args, "expand", False)
    max_children = _integer(args, "max_children", 50, 0, 50_000)
    sample = _integer(args, "sample", 50, 0, 1000)
    argv = [str(url), "--json"]
    if expand:
        argv.extend(["--expand", "--max-children", str(max_children), "--sample", str(sample)])
    timeout = _timeout(args, 300)
    return _finish("seo_sitemap", seo_runtime.run_script(settings, "sitemap_discovery.py", argv, timeout), timeout)


def _content_quality(settings: Settings, args: Dict[str, Any]) -> Outcome:
    source = _text(args, "source", required=True)
    if source.startswith(("http://", "https://")):
        raise ToolError(
            "seo_content_quality scores a local text or HTML file, not a URL. "
            "Fetch the page first with seo_fetch_page, or crawl the site and pass the saved artifact."
        )
    path = settings.resolve_file(source)
    if not path.is_file():
        raise ToolError(f"The file was not found at {path}. Pass an absolute path, or a path relative to the configured working directory.")
    threshold = _integer(args, "threshold", 60, 0, 100)
    timeout = _timeout(args, 120)
    argv = ["--json", "--threshold", str(threshold), str(path)]
    return _finish("seo_content_quality", seo_runtime.run_script(settings, "content_quality.py", argv, timeout), timeout)


def _agentic(settings: Settings, args: Dict[str, Any]) -> Outcome:
    url = _text(args, "url", required=True)
    argv = [str(url), "--json"]
    if _flag(args, "ua_matrix", False):
        argv.append("--ua-matrix")
    timeout = _timeout(args, 300)
    return _finish("seo_agentic", seo_runtime.run_script(settings, "agentic_check.py", argv, timeout), timeout)


def _transport(settings: Settings, args: Dict[str, Any]) -> Outcome:
    url = _text(args, "url", required=True)
    request_timeout = _number(args, "request_timeout", 10.0, 1.0, 60.0)
    timeout = _timeout(args, 180)
    argv = [str(url), "--json", "--timeout", f"{request_timeout:g}"]
    return _finish("seo_transport", seo_runtime.run_script(settings, "transport_check.py", argv, timeout), timeout)


def _pagespeed(settings: Settings, args: Dict[str, Any]) -> Outcome:
    url = _text(args, "url", required=True)
    strategy = _choice(args, "strategy", ("both", "mobile", "desktop"), "both")
    mode = _choice(args, "mode", ("all", "psi", "crux"), "all")
    argv = [str(url), "--json", "--strategy", strategy]
    if mode == "psi":
        argv.append("--psi-only")
    elif mode == "crux":
        argv.append("--crux-only")
    form_factor = _text(args, "form_factor")
    if form_factor is not None:
        if form_factor not in ("PHONE", "DESKTOP", "TABLET"):
            raise ToolError("'form_factor' must be one of: PHONE, DESKTOP, TABLET.")
        argv.extend(["--form-factor", form_factor])
    timeout = _timeout(args, 300)
    return _finish("seo_pagespeed", seo_runtime.run_script(settings, "pagespeed_check.py", argv, timeout), timeout)


def _drift(settings: Settings, args: Dict[str, Any]) -> Outcome:
    action = _choice(args, "action", ("baseline", "compare", "history"), "history")
    url = _text(args, "url", required=True)
    script = {"baseline": "drift_baseline.py", "compare": "drift_compare.py", "history": "drift_history.py"}[action]
    argv = [str(url)]
    if action != "history" and _flag(args, "skip_cwv", False):
        argv.append("--skip-cwv")
    if action == "compare" and args.get("baseline_id") is not None:
        argv.extend(["--baseline-id", str(_integer(args, "baseline_id", 1, 1, 2_000_000_000))])
    if action == "history":
        argv.extend(["--limit", str(_integer(args, "limit", 20, 1, 500))])
    timeout = _timeout(args, 600 if action == "baseline" else 300)
    return _finish(f"seo_drift ({action})", seo_runtime.run_script(settings, script, argv, timeout), timeout)


def _audit_validate(settings: Settings, args: Dict[str, Any]) -> Outcome:
    audit_file = _text(args, "audit_file", required=True)
    path = settings.resolve_file(audit_file)
    if not path.is_file():
        raise ToolError(f"The audit file was not found at {path}. Pass an absolute path, or a path relative to the configured working directory.")
    argv = ["--json"]
    if _flag(args, "strict", False):
        argv.append("--strict")
    output_dir = _text(args, "output_dir")
    if output_dir:
        target = settings.resolve_file(output_dir)
        if not target.is_dir():
            raise ToolError(f"The output folder does not exist: {target}")
        argv.extend(["--output-dir", str(target)])
    argv.append(str(path))
    timeout = _timeout(args, 180)
    return _finish("seo_audit_validate", seo_runtime.run_script(settings, "validate_audit_data.py", argv, timeout), timeout)


def _run(settings: Settings, args: Dict[str, Any]) -> Outcome:
    script = _text(args, "script", required=True, limit=128)
    if not SCRIPT_NAME.match(script) or script not in CORE_SCRIPTS:
        raise ToolError(
            f"'{script}' is not an allowlisted claude-seo script. "
            "Pass a bundled basename such as schema_generate.py, keyword_discover.py or gsc_query.py."
        )
    extension = _text(args, "extension", limit=64)
    if extension and not EXTENSION_NAME.match(extension):
        raise ToolError("'extension' must be a lowercase extension name such as dataforseo.")
    raw_args = args.get("args") or []
    if not isinstance(raw_args, list) or len(raw_args) > 64:
        raise ToolError("'args' must be an array of at most 64 strings.")
    script_args: List[str] = []
    total = 0
    for item in raw_args:
        if not isinstance(item, str) or "\x00" in item or len(item) > 8192:
            raise ToolError("Every item in 'args' must be a string of at most 8192 characters without NUL.")
        total += len(item)
        script_args.append(item)
    if total > 65536:
        raise ToolError("'args' is longer than 65536 characters.")
    timeout = _timeout(args, 300)
    return _finish(f"seo_run {script}", seo_runtime.run_script(settings, script, script_args, timeout, extension), timeout)


def _reference(settings: Settings, args: Dict[str, Any]) -> Outcome:
    available = sorted(path.name for path in REFERENCES_DIR.glob("*.md"))
    name = _text(args, "name", limit=128)
    if not name:
        return Outcome(
            "Bundled claude-seo references:\n" + "\n".join(f"- {item}" for item in available),
            {"references": available},
        )
    if not REFERENCE_NAME.match(name) or name not in available:
        raise ToolError(
            f"No bundled reference named '{name}'. Available: " + ", ".join(available)
        )
    text = (REFERENCES_DIR / name).read_text(encoding="utf-8", errors="replace")
    clipped, dropped = seo_runtime.bound(text, 60_000)
    if dropped:
        clipped += "\n\n[This reference is longer than 60,000 characters; the middle was omitted.]"
    return Outcome(clipped, {"name": name, "characters": len(text), "truncated": dropped})


# --------------------------------------------------------------------------
# Dispatch table.
# --------------------------------------------------------------------------

_HANDLERS = {
    "seo_doctor": _doctor,
    "seo_setup": _setup,
    "seo_fetch_page": _fetch_page,
    "seo_page_check": _page_check,
    "seo_crawl": _crawl,
    "seo_sitemap": _sitemap,
    "seo_content_quality": _content_quality,
    "seo_agentic": _agentic,
    "seo_transport": _transport,
    "seo_pagespeed": _pagespeed,
    "seo_drift": _drift,
    "seo_audit_validate": _audit_validate,
    "seo_run": _run,
    "seo_reference": _reference,
}


def tool_names() -> List[str]:
    return sorted(_HANDLERS)


def call_tool(settings: Settings, name: str, arguments: Dict[str, Any]) -> Outcome:
    """Validate and dispatch one tool call."""
    handler = _HANDLERS.get(name)
    if handler is None:
        raise ToolError(f"Unknown tool '{name}'.")
    if not isinstance(arguments, dict):
        raise ToolError("Tool arguments must be a JSON object.")
    try:
        return handler(settings, arguments)
    except ToolError:
        raise
    except Exception as exc:  # never let a bug kill the MCP session
        return Outcome(
            f"{name} hit an unexpected bridge error: {exc.__class__.__name__}: {exc}",
            {"bridgeError": exc.__class__.__name__},
            is_error=True,
        )
