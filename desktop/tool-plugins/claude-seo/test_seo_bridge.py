#!/usr/bin/env python3
"""End-to-end check for the claude-seo bridge, without network or dependencies.

The test starts the real MCP server over stdio against a temporary fake
claude-seo checkout. The fake checkout's ``scripts/runtime.py`` answers
``doctor``, ``setup`` and ``run`` the way claude-seo's runtime does, so the
protocol, the manifest, argument validation and error mapping are all exercised
without installing claude-seo's requirements or touching a live site.
"""

from __future__ import annotations

import json
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any, Dict, List, Optional

PLUGIN_DIR = Path(__file__).resolve().parent
BRIDGE = PLUGIN_DIR / "seo_bridge.py"
MANIFEST = PLUGIN_DIR / "tool-plugin.json"

# The stand-in runtime: same CLI surface the bridge uses, deterministic output.
STUB_RUNTIME = r'''
import json
import sys

argv = sys.argv[1:]
if not argv:
    sys.exit(2)
command = argv[0]
if command == "doctor":
    print(json.dumps({
        "ready": True, "mode": "test", "plugin_version": "0.0.0-test",
        "python_version": "3.13", "browser_ready": False, "reasons": [],
    }))
elif command == "setup":
    print("stub setup complete")
elif command == "run":
    rest = argv[1:]
    if rest and rest[0] == "--extension":
        rest = rest[2:]
    if not rest:
        sys.exit(2)
    script, script_args = rest[0], rest[1:]
    if "--fail" in script_args:
        sys.stderr.write("stub failure detail\n")
        sys.exit(3)
    print(json.dumps({
        "script": script,
        "args": script_args,
        "status_code": 200,
        "url": script_args[0] if script_args else None,
        "findings": [{"id": "stub-finding", "severity": "high"}],
    }))
else:
    sys.exit(2)
'''


class Session:
    """One live MCP stdio session."""

    def __init__(self, extra_args: Optional[List[str]] = None) -> None:
        self.process = subprocess.Popen(
            [sys.executable, str(BRIDGE), *(extra_args or [])],
            cwd=str(PLUGIN_DIR),
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            bufsize=1,
        )
        self.next_id = 0

    def request(self, method: str, params: Optional[Dict[str, Any]] = None) -> Dict[str, Any]:
        self.next_id += 1
        message: Dict[str, Any] = {"jsonrpc": "2.0", "id": self.next_id, "method": method}
        if params is not None:
            message["params"] = params
        assert self.process.stdin is not None
        self.process.stdin.write(json.dumps(message) + "\n")
        self.process.stdin.flush()
        assert self.process.stdout is not None
        line = self.process.stdout.readline()
        if not line.strip():
            stderr = self.process.stderr.read() if self.process.stderr else ""
            raise AssertionError(f"no reply to {method}; stderr={stderr!r}")
        reply = json.loads(line)
        assert reply.get("id") == self.next_id, reply
        return reply

    def initialize(self) -> Dict[str, Any]:
        reply = self.request(
            "initialize",
            {"protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "test", "version": "0"}},
        )
        assert reply["result"]["serverInfo"]["name"] == "claude-seo", reply
        assert "tools" in reply["result"]["capabilities"], reply
        # The client's initialized notification must not produce a reply.
        assert self.process.stdin is not None
        self.process.stdin.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}) + "\n")
        self.process.stdin.flush()
        return reply

    def call(self, tool: str, arguments: Optional[Dict[str, Any]] = None) -> Dict[str, Any]:
        return self.request("tools/call", {"name": tool, "arguments": arguments or {}})["result"]

    def close(self) -> None:
        if self.process.stdin:
            self.process.stdin.close()
        self.process.wait(timeout=30)
        if self.process.stderr:
            self.process.stderr.close()
        if self.process.stdout:
            self.process.stdout.close()


def make_fake_checkout(root: Path) -> None:
    scripts = root / "scripts"
    scripts.mkdir(parents=True)
    (scripts / "runtime.py").write_text(STUB_RUNTIME, encoding="utf-8")
    (root / "requirements.txt").write_text("stub\n", encoding="utf-8")


def assert_error(result: Dict[str, Any], needle: str) -> None:
    assert result.get("isError") is True, result
    text = result["content"][0]["text"]
    assert needle.lower() in text.lower(), text


def check_skill() -> None:
    """The bundled skill must parse and name every reference it ships."""
    skill = PLUGIN_DIR / "skills" / "claude-seo" / "SKILL.md"
    text = skill.read_text(encoding="utf-8")
    assert text.startswith("---\n"), "SKILL.md needs YAML frontmatter"
    front, body = text[4:].split("\n---\n", 1)
    fields = {
        line.split(":", 1)[0].strip(): line.split(":", 1)[1].strip()
        for line in front.splitlines()
        if ":" in line and not line.startswith((" ", "\t"))
    }
    assert fields.get("name") == "claude-seo", fields
    assert len(fields.get("description", "")) > 40, fields
    references = sorted(path.name for path in (skill.parent / "references").glob("*.md"))
    assert len(references) >= 10, references
    for name in references:
        assert name in body, f"{name} is shipped but not listed in SKILL.md"
    assert (skill.parent / "LICENSE.txt").is_file(), "upstream licence must travel with the references"


def main() -> int:
    workspace = Path(tempfile.mkdtemp(prefix="claude-seo-bridge-"))
    checkout = workspace / "claude-seo"
    make_fake_checkout(checkout)
    missing = workspace / "empty"
    missing.mkdir()
    failures = 0

    def check(name: str, fn) -> None:
        nonlocal failures
        try:
            fn()
            print(f"ok   {name}")
        except AssertionError as exc:
            failures += 1
            print(f"FAIL {name}: {exc}")

    manifest = json.loads(MANIFEST.read_text(encoding="utf-8"))
    manifest_tools = {tool["name"]: tool for tool in manifest["tools"]}

    session = Session(["--seo-root", str(checkout), "--python", sys.executable])
    try:
        check("initialize", session.initialize)

        def list_tools() -> None:
            reply = session.request("tools/list")
            tools = {tool["name"]: tool for tool in reply["result"]["tools"]}
            assert set(tools) == set(manifest_tools), (sorted(tools), sorted(manifest_tools))
            for name, tool in tools.items():
                declared = manifest_tools[name]
                assert tool["description"] == declared["description"], name
                assert tool["inputSchema"] == declared["inputSchema"], name
                assert declared["options"]["instructions"].strip(), name
            assert manifest["execution"]["transport"] == "stdio", manifest["execution"]

        check("catalog matches tool-plugin.json", list_tools)
        check("doctor is ready", lambda: _doctor(session))

        def fetch_roundtrip() -> None:
            result = session.call("seo_fetch_page", {"url": "https://example.com", "render": "never", "max_text": 500})
            assert result["isError"] is False, result
            payload = result["structuredContent"]["result"]
            assert payload["script"] == "fetch_page.py", payload
            assert "https://example.com" in payload["args"], payload
            assert "--render" in payload["args"] and "never" in payload["args"], payload
            assert payload["status_code"] == 200, payload

        check("typed tool maps to claude-seo argv", fetch_roundtrip)

        def run_allowlisted() -> None:
            result = session.call("seo_run", {"script": "seo_updates.py", "args": ["--json", "--limit", "5"]})
            assert result["isError"] is False, result
            payload = result["structuredContent"]["result"]
            assert payload["script"] == "seo_updates.py", payload
            assert payload["args"] == ["--json", "--limit", "5"], payload

        check("escape hatch passes arguments verbatim", run_allowlisted)

        def rejects_unknown_script() -> None:
            assert_error(session.call("seo_run", {"script": "rm_rf.py"}), "not an allowlisted")

        check("escape hatch rejects an unknown script", rejects_unknown_script)

        def rejects_unknown_field() -> None:
            assert_error(session.call("seo_fetch_page", {"url": "https://example.com", "nope": 1}), "not a known field")

        check("closed schemas reject unknown fields", rejects_unknown_field)

        def rejects_missing_required() -> None:
            assert_error(session.call("seo_fetch_page", {}), "url is required")

        check("required arguments are enforced", rejects_missing_required)

        def rejects_bad_enum() -> None:
            assert_error(session.call("seo_fetch_page", {"url": "https://example.com", "render": "sometimes"}), "must be one of")

        check("enums are enforced", rejects_bad_enum)

        def reports_failure() -> None:
            result = session.call("seo_run", {"script": "seo_updates.py", "args": ["--fail"]})
            assert_error(result, "exit code 3")
            assert "stub failure detail" in result["content"][0]["text"], result

        check("a failing script becomes an error result", reports_failure)

        def reference_lists() -> None:
            result = session.call("seo_reference", {})
            assert result["isError"] is False, result
            assert "quality-gates.md" in result["content"][0]["text"], result
            assert "cwv-thresholds.md" in result["structuredContent"]["references"], result

        check("bundled references are listable", reference_lists)

        def reference_reads() -> None:
            result = session.call("seo_reference", {"name": "quality-gates.md"})
            assert result["isError"] is False, result
            assert len(result["content"][0]["text"]) > 500, result

        check("a bundled reference is readable", reference_reads)

        def reference_rejects_traversal() -> None:
            assert_error(session.call("seo_reference", {"name": "../seo_bridge.py"}), "no bundled reference")

        check("reference names cannot escape the folder", reference_rejects_traversal)

        def doctor_reports_references() -> None:
            result = session.call("seo_doctor")
            assert result["isError"] is False, result
            assert result["structuredContent"]["runtime"]["ready"] is True, result
            assert result["structuredContent"]["seoRoot"]["source"] == "argument", result

        check("doctor reports the resolved root and runtime", doctor_reports_references)
    finally:
        session.close()

    outside = Session(["--seo-root", str(missing), "--python", sys.executable])
    try:
        outside.initialize()

        def missing_root() -> None:
            result = outside.call("seo_doctor")
            assert_error(result, "does not contain scripts/runtime.py")
            assert "seo-root" in result["content"][0]["text"], result

        check("an invalid explicit root is reported", missing_root)

        def refuses_to_run() -> None:
            assert_error(outside.call("seo_fetch_page", {"url": "https://example.com"}), "runtime.py")

        check("tools refuse to run without a root", refuses_to_run)

        def setup_reports() -> None:
            result = outside.call("seo_setup")
            assert result["isError"] is True, result

        check("setup without a root fails clearly", setup_reports)
    finally:
        outside.close()

    selftest = subprocess.run(
        [sys.executable, str(BRIDGE), "--selftest", "--seo-root", str(checkout)],
        cwd=str(PLUGIN_DIR),
        capture_output=True,
        text=True,
        encoding="utf-8",
    )
    try:
        payload = json.loads(selftest.stdout.strip())
        assert payload["ok"] is True, payload
        assert payload["runtime"]["ready"] is True, payload
        assert "seo_fetch_page" in payload["tools"], payload
        print("ok   --selftest prints one JSON status line")
    except (ValueError, AssertionError, KeyError) as exc:
        failures += 1
        print(f"FAIL --selftest: {exc} {selftest.stdout!r} {selftest.stderr!r}")

    shutil.rmtree(workspace, ignore_errors=True)
    try:
        check_skill()
        print("ok   bundled skill frontmatter and reference index")
    except AssertionError as exc:
        failures += 1
        print(f"FAIL bundled skill: {exc}")
    print(f"\n{'all checks passed' if failures == 0 else f'{failures} check(s) failed'}")
    return 0 if failures == 0 else 1


def _doctor(session: Session) -> None:
    result = session.call("seo_doctor")
    assert result["isError"] is False, result
    assert result["structuredContent"]["runtime"]["ready"] is True, result


if __name__ == "__main__":
    raise SystemExit(main())
