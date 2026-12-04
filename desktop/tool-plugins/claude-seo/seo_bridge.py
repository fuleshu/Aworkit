#!/usr/bin/env python3
"""MCP stdio server that exposes the claude-seo toolkit as Aworkit tools.

Standard output carries one JSON-RPC 2.0 message per line and nothing else;
diagnostics go to standard error. The bridge itself is standard-library only and
delegates every SEO task to the configured claude-seo checkout through its own
runtime launcher, which owns the virtual environment and the script allowlist.
"""

from __future__ import annotations

import argparse
import json
import sys
from typing import Any, Dict, List, Optional, Sequence

import seo_runtime
import seo_tools
from seo_runtime import Settings, ToolError
from seo_tool_catalog import TOOL_DEFINITIONS, catalog

PROTOCOL_VERSION = "2024-11-05"
SERVER_NAME = "claude-seo"
SERVER_VERSION = "1.0.0"


# --------------------------------------------------------------------------
# Schema validation: the catalog promises closed schemas, so enforce them here.
# --------------------------------------------------------------------------


def validate_arguments(schema: Dict[str, Any], value: Any, path: str = "arguments") -> List[str]:
    """Validate one argument object against the subset of JSON Schema used here."""
    errors: List[str] = []
    expected = schema.get("type")
    if expected == "object":
        if not isinstance(value, dict):
            return [f"{path} must be an object."]
        properties = schema.get("properties") or {}
        for name in schema.get("required") or []:
            if name not in value:
                errors.append(f"{path}.{name} is required.")
        if schema.get("additionalProperties") is False:
            for name in value:
                if name not in properties:
                    errors.append(f"{path}.{name} is not a known field.")
        for name, item in value.items():
            if name in properties:
                errors.extend(validate_arguments(properties[name], item, f"{path}.{name}"))
        return errors
    if expected == "array":
        if not isinstance(value, list):
            return [f"{path} must be an array."]
        limit = schema.get("maxItems")
        if isinstance(limit, int) and len(value) > limit:
            errors.append(f"{path} has more than {limit} items.")
        items = schema.get("items")
        if isinstance(items, dict):
            for index, item in enumerate(value):
                errors.extend(validate_arguments(items, item, f"{path}[{index}]"))
        return errors
    if expected == "string":
        if not isinstance(value, str):
            return [f"{path} must be a string."]
        allowed = schema.get("enum")
        if allowed and value not in allowed:
            errors.append(f"{path} must be one of: {', '.join(allowed)}.")
        pattern = schema.get("pattern")
        if pattern:
            import re

            if re.fullmatch(pattern, value) is None:
                errors.append(f"{path} does not match {pattern}.")
        return errors
    if expected == "integer":
        if isinstance(value, bool) or not isinstance(value, int):
            return [f"{path} must be an integer."]
    elif expected == "number":
        if isinstance(value, bool) or not isinstance(value, (int, float)):
            return [f"{path} must be a number."]
    elif expected == "boolean":
        if not isinstance(value, bool):
            return [f"{path} must be a boolean."]
    low, high = schema.get("minimum"), schema.get("maximum")
    if isinstance(value, (int, float)) and not isinstance(value, bool):
        if isinstance(low, (int, float)) and value < low:
            errors.append(f"{path} must be at least {low}.")
        if isinstance(high, (int, float)) and value > high:
            errors.append(f"{path} must be at most {high}.")
    return errors


# --------------------------------------------------------------------------
# JSON-RPC.
# --------------------------------------------------------------------------


def send(payload: Dict[str, Any]) -> None:
    sys.stdout.write(json.dumps(payload, ensure_ascii=False) + "\n")
    sys.stdout.flush()


def reply(request_id: Any, result: Dict[str, Any]) -> None:
    send({"jsonrpc": "2.0", "id": request_id, "result": result})


def fail(request_id: Any, code: int, message: str) -> None:
    send({"jsonrpc": "2.0", "id": request_id, "error": {"code": code, "message": message}})


def tool_result(outcome: seo_tools.Outcome) -> Dict[str, Any]:
    """The MCP result for one tool call: readable text plus structured data."""
    result: Dict[str, Any] = {
        "content": [{"type": "text", "text": outcome.text}],
        "isError": outcome.is_error,
    }
    if outcome.structured is not None:
        result["structuredContent"] = outcome.structured
    return result


def handle_call(settings: Settings, request_id: Any, params: Any) -> None:
    if not isinstance(params, dict):
        fail(request_id, -32602, "tools/call params must be an object")
        return
    name = params.get("name")
    if not isinstance(name, str) or not name:
        fail(request_id, -32602, "tools/call requires a tool name")
        return
    definition = next((entry for entry in TOOL_DEFINITIONS if entry["name"] == name), None)
    if definition is None:
        reply(request_id, tool_result(seo_tools.Outcome(f"Unknown tool '{name}'.", is_error=True)))
        return
    arguments = params.get("arguments")
    if arguments is None:
        arguments = {}
    errors = validate_arguments(definition["inputSchema"], arguments)
    if errors:
        reply(request_id, tool_result(seo_tools.Outcome("Invalid arguments:\n" + "\n".join(errors), is_error=True)))
        return
    try:
        outcome = seo_tools.call_tool(settings, name, arguments)
    except ToolError as exc:
        reply(request_id, tool_result(seo_tools.Outcome(str(exc), is_error=True)))
        return
    except Exception as exc:  # a bridge bug must not end the session
        reply(
            request_id,
            tool_result(
                seo_tools.Outcome(
                    f"{name} failed inside the bridge: {exc.__class__.__name__}: {exc}",
                    is_error=True,
                )
            ),
        )
        return
    reply(request_id, tool_result(outcome))


def handle(settings: Settings, message: Dict[str, Any]) -> None:
    request_id = message.get("id")
    method = message.get("method")
    if not isinstance(method, str):
        fail(request_id, -32600, "Unsupported JSON-RPC message")
        return
    if method == "initialize":
        reply(
            request_id,
            {
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {"tools": {"listChanged": False}},
                "serverInfo": {"name": SERVER_NAME, "version": SERVER_VERSION},
            },
        )
    elif method == "ping":
        reply(request_id, {})
    elif method == "tools/list":
        reply(request_id, {"tools": catalog()})
    elif method == "tools/call":
        handle_call(settings, request_id, message.get("params"))
    elif method.startswith("notifications/"):
        return
    else:
        fail(request_id, -32601, f"Method not found: {method}")


def serve(settings: Settings) -> int:
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            message = json.loads(line)
        except ValueError as exc:
            fail(None, -32700, f"Invalid JSON: {exc}")
            continue
        if isinstance(message, list):
            fail(None, -32600, "Batch requests are not supported")
            continue
        if not isinstance(message, dict):
            fail(None, -32600, "Unsupported JSON-RPC message")
            continue
        if message.get("id") is None:
            # A notification: nothing to answer, and never an error for one.
            continue
        try:
            handle(settings, message)
        except Exception as exc:  # keep serving whatever a single message did
            fail(message.get("id"), -32603, f"Bridge error: {exc}")
    return 0


# --------------------------------------------------------------------------
# Startup.
# --------------------------------------------------------------------------


def build_settings(args: argparse.Namespace) -> Settings:
    return Settings(
        seo_root=args.seo_root,
        python=args.python,
        data_dir=args.data_dir,
        workdir=args.workdir,
        default_timeout=args.timeout,
        max_text_chars=args.max_text_chars,
    )


def selftest(settings: Settings) -> int:
    """One JSON status line, so the package can be checked without the desktop app."""
    payload: Dict[str, Any] = {
        "server": SERVER_NAME,
        "version": SERVER_VERSION,
        "tools": seo_tools.tool_names(),
        "seoRoot": settings.describe_root(),
        "checkedPaths": settings.root_candidates,
        "interpreter": settings.python,
        "interpreterVersion": seo_runtime.python_version(settings),
        "references": sorted(path.name for path in seo_tools.REFERENCES_DIR.glob("*.md")),
    }
    if settings.root is not None:
        status, probe = seo_runtime.runtime_doctor(settings)
        payload["runtime"] = status
        if status is None:
            payload["runtimeProbe"] = {
                "exitCode": probe.exit_code,
                "spawnError": probe.spawn_error,
                "stderr": probe.stderr_tail(6),
            }
    payload["ok"] = settings.root is not None
    print(json.dumps(payload, ensure_ascii=False))
    return 0 if payload["ok"] else 1


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="seo_bridge",
        description="MCP stdio bridge from Aworkit to a claude-seo checkout",
    )
    parser.add_argument("--seo-root", help="Absolute path to the claude-seo checkout")
    parser.add_argument("--python", default="python", help="Interpreter that launches claude-seo's runtime (Python 3.11-3.14)")
    parser.add_argument("--data-dir", help="Override claude-seo's runtime data directory")
    parser.add_argument("--workdir", help="Base directory for relative file arguments")
    parser.add_argument("--timeout", type=int, default=300, help="Default per-tool timeout in seconds")
    parser.add_argument("--max-text-chars", type=int, default=24000, help="Character bound for a tool's text block")
    parser.add_argument("--selftest", action="store_true", help="Print one JSON status line and exit")
    parser.add_argument("--version", action="store_true", help="Print the bridge version and exit")
    return parser


def main(argv: Optional[Sequence[str]] = None) -> int:
    for stream in (sys.stdout, sys.stderr):
        reconfigure = getattr(stream, "reconfigure", None)
        if reconfigure:
            reconfigure(encoding="utf-8", errors="replace")
    args = build_parser().parse_args(argv)
    if args.version:
        print(SERVER_VERSION)
        return 0
    settings = build_settings(args)
    if args.selftest:
        return selftest(settings)
    return serve(settings)


if __name__ == "__main__":
    raise SystemExit(main())
