"""Locate a claude-seo checkout and run its bundled tools through its runtime.

Only the Python standard library is used here: this module is imported by the
Aworkit MCP bridge, which must start even when the claude-seo virtual
environment is missing or broken. All claude-seo work is delegated to
``scripts/runtime.py`` inside the configured checkout, which owns the managed
virtual environment, the script allowlist and the Playwright browser path.
"""

from __future__ import annotations

import json
import os
import re
import signal
import subprocess
import sys
import time
from pathlib import Path
from typing import Any, Dict, List, Optional, Sequence, Tuple

PLUGIN_DIR = Path(__file__).resolve().parent
POINTER_FILE = PLUGIN_DIR / "seo-root.txt"
VENDORED_ROOT = PLUGIN_DIR / "vendor" / "claude-seo"
RUNTIME_RELATIVE = Path("scripts") / "runtime.py"
MIN_TIMEOUT_SECONDS = 5
MAX_TIMEOUT_SECONDS = 3600

# Control sequences some tools still emit when they think they are on a terminal.
_ANSI = re.compile(r"\x1b\[[0-9;?]*[A-Za-z]")
# Credential-shaped text that must never travel into a model result.
_SECRET_PATTERNS = (
    (re.compile(r"(?i)\b(bearer)\s+[A-Za-z0-9._~+/=-]{8,}"), r"\1 <redacted>"),
    (re.compile(r"(?i)\b(api[_-]?key|access[_-]?token|token|secret|password)(\s*[=:]\s*)[^\s\"'&,;]{6,}"), r"\1\2<redacted>"),
    (re.compile(r"(?i)([?&](?:key|token|api_key|apikey|access_token)=)[^&\s]{6,}"), r"\1<redacted>"),
)


class ExecResult:
    """One finished (or failed to start) child process."""

    def __init__(
        self,
        argv: Sequence[str],
        stdout: str = "",
        stderr: str = "",
        exit_code: Optional[int] = None,
        timed_out: bool = False,
        duration_ms: int = 0,
        spawn_error: Optional[str] = None,
    ) -> None:
        self.argv = list(argv)
        self.stdout = stdout
        self.stderr = stderr
        self.exit_code = exit_code
        self.timed_out = timed_out
        self.duration_ms = duration_ms
        self.spawn_error = spawn_error

    @property
    def ok(self) -> bool:
        return self.spawn_error is None and not self.timed_out and self.exit_code == 0

    def stderr_tail(self, lines: int = 12, width: int = 400) -> str:
        kept = [line.rstrip()[:width] for line in self.stderr.splitlines() if line.strip()]
        return "\n".join(kept[-lines:])

    def as_dict(self) -> Dict[str, Any]:
        return {
            "exitCode": self.exit_code,
            "timedOut": self.timed_out,
            "durationMs": self.duration_ms,
            "spawnError": self.spawn_error,
        }


class Settings:
    """Resolved plugin configuration, frozen for the life of the MCP process."""

    def __init__(
        self,
        seo_root: Optional[str],
        python: str,
        data_dir: Optional[str],
        workdir: Optional[str],
        default_timeout: int,
        max_text_chars: int,
    ) -> None:
        self.root, self.root_source, self.root_candidates = resolve_root(seo_root)
        self.python = python or "python"
        self.data_dir = (data_dir or "").strip() or None
        self.workdir = Path(workdir).expanduser() if workdir else PLUGIN_DIR
        self.default_timeout = clamp_timeout(default_timeout, 300)
        self.max_text_chars = max(2000, min(int(max_text_chars), 200_000))

    @property
    def runtime_path(self) -> Optional[Path]:
        return self.root / RUNTIME_RELATIVE if self.root else None

    def describe_root(self) -> Dict[str, Any]:
        """A path-free summary, so a diagnostic never leaks the user's layout."""
        return {
            "configured": self.root is not None,
            "source": self.root_source,
            "runtimeScriptPresent": bool(self.runtime_path and self.runtime_path.is_file()),
        }

    def child_environment(self) -> Dict[str, str]:
        """The child environment: inherited OS values plus explicit claude-seo settings."""
        env = os.environ.copy()
        env["PYTHONUTF8"] = "1"
        env["PYTHONIOENCODING"] = "utf-8"
        if self.data_dir:
            env["CLAUDE_SEO_DATA_DIR"] = self.data_dir
        return env

    def resolve_file(self, value: str) -> Path:
        """Resolve a user-supplied path against the configured working directory."""
        path = Path(value).expanduser()
        return path if path.is_absolute() else (self.workdir / path)


def clamp_timeout(value: Any, fallback: int) -> int:
    """Keep a per-call timeout inside the range the bridge promises."""
    try:
        seconds = int(value)
    except (TypeError, ValueError):
        seconds = fallback
    return max(MIN_TIMEOUT_SECONDS, min(seconds, MAX_TIMEOUT_SECONDS))


def resolve_root(explicit: Optional[str]) -> Tuple[Optional[Path], str, List[str]]:
    """Find the claude-seo checkout in a documented order.

    Order: the ``--seo-root`` argument, the ``CLAUDE_SEO_ROOT`` environment
    value, the ``seo-root.txt`` pointer file beside this module, then a
    ``vendor/claude-seo`` copy inside the plugin. An explicit argument or
    environment value is authoritative: if it does not contain
    ``scripts/runtime.py`` the root is reported invalid instead of silently
    falling back to another checkout.
    """
    checked: List[str] = []

    def accept(source: str, raw: str) -> Tuple[Optional[Path], str, List[str]]:
        path = Path(raw).expanduser()
        path = path if path.is_absolute() else (PLUGIN_DIR / path)
        checked.append(str(path))
        if (path / RUNTIME_RELATIVE).is_file():
            return path.resolve(), source, checked
        return None, f"{source}-invalid", checked

    if explicit and explicit.strip():
        return accept("argument", explicit.strip())
    env_value = (os.environ.get("CLAUDE_SEO_ROOT") or "").strip()
    if env_value:
        return accept("environment", env_value)
    pointer = _pointer_value(POINTER_FILE)
    if pointer:
        root, source, checked = accept("seo-root.txt", pointer)
        if root is not None:
            return root, source, checked
    checked.append(str(VENDORED_ROOT))
    if (VENDORED_ROOT / RUNTIME_RELATIVE).is_file():
        return VENDORED_ROOT.resolve(), "vendored", checked
    return None, "missing", checked


def _pointer_value(path: Path) -> Optional[str]:
    """First meaningful line of the pointer file; blank means not configured."""
    try:
        for line in path.read_text(encoding="utf-8").splitlines():
            stripped = line.strip()
            if stripped and not stripped.startswith("#"):
                return stripped
    except OSError:
        return None
    return None


def execute(
    argv: Sequence[str],
    cwd: Path,
    env: Dict[str, str],
    timeout: int,
) -> ExecResult:
    """Run one argv-only child, bounded by a timeout that kills its whole tree.

    A timeout is never reported as a result: the caller turns it into an error
    that names the timeout and how to raise it.
    """
    started = time.monotonic()
    popen_kwargs: Dict[str, Any] = {
        "cwd": str(cwd),
        "env": env,
        "stdin": subprocess.DEVNULL,
        "stdout": subprocess.PIPE,
        "stderr": subprocess.PIPE,
    }
    if os.name == "nt":
        popen_kwargs["creationflags"] = subprocess.CREATE_NEW_PROCESS_GROUP
    else:
        popen_kwargs["start_new_session"] = True
    try:
        process = subprocess.Popen(list(argv), **popen_kwargs)
    except FileNotFoundError:
        return ExecResult(argv, spawn_error=f"executable not found: {argv[0]}")
    except OSError as exc:
        return ExecResult(argv, spawn_error=str(exc))
    timed_out = False
    try:
        stdout_bytes, stderr_bytes = process.communicate(timeout=timeout)
    except subprocess.TimeoutExpired:
        timed_out = True
        _terminate_tree(process)
        try:
            stdout_bytes, stderr_bytes = process.communicate(timeout=10)
        except subprocess.TimeoutExpired:
            stdout_bytes, stderr_bytes = b"", b""
    duration_ms = int((time.monotonic() - started) * 1000)
    return ExecResult(
        argv,
        stdout=_decode(stdout_bytes),
        stderr=_decode(stderr_bytes),
        exit_code=None if timed_out else process.returncode,
        timed_out=timed_out,
        duration_ms=duration_ms,
    )


def _terminate_tree(process: subprocess.Popen) -> None:
    """Stop the child and everything it started (Chromium, pip, node)."""
    if os.name == "nt":
        subprocess.run(
            ["taskkill", "/F", "/T", "/PID", str(process.pid)],
            capture_output=True,
            check=False,
        )
        return
    try:
        os.killpg(os.getpgid(process.pid), signal.SIGKILL)
    except OSError:
        process.kill()


def _decode(raw: Optional[bytes]) -> str:
    if not raw:
        return ""
    text = raw.decode("utf-8", errors="replace")
    return _ANSI.sub("", text).replace("\r\n", "\n")


def redact(text: str) -> str:
    """Strip credential-shaped values from anything shown to the model."""
    for pattern, replacement in _SECRET_PATTERNS:
        text = pattern.sub(replacement, text)
    return text


def bound(text: str, limit: int) -> Tuple[str, bool]:
    """Clamp text to a character budget and say whether anything was dropped."""
    if len(text) <= limit:
        return text, False
    half = max(1, limit // 2)
    return text[:half] + "\n...[middle omitted]...\n" + text[-half:], True


class ToolError(Exception):
    """A tool-level failure: reported to the model as an error result."""


def root_error_message(settings: Settings) -> str:
    """The one explanation for a missing or invalid claude-seo checkout."""
    tried = "\n".join(f"  - {path}" for path in settings.root_candidates)
    reason = (
        "The configured claude-seo path does not contain scripts/runtime.py."
        if settings.root_source.endswith("-invalid")
        else "The claude-seo checkout is not configured, so no SEO script can run."
    )
    return (
        reason
        + "\nSet the checkout folder in Settings > Tool Plugins > Claude SEO > Arguments as the "
        "value after --seo-root, or put it on its own line in seo-root.txt inside this plugin, "
        "or set CLAUDE_SEO_ROOT."
        + f"\nPaths checked:\n{tried}"
    )


def require_root(settings: Settings) -> Path:
    if settings.root is None:
        raise ToolError(root_error_message(settings))
    return settings.root


def python_version(settings: Settings) -> Optional[str]:
    """The configured interpreter's ``major.minor.patch``, or None if it will not run."""
    result = execute(
        [settings.python, "-c", "import sys; print('%d.%d.%d' % sys.version_info[:3])"],
        cwd=settings.workdir,
        env=settings.child_environment(),
        timeout=30,
    )
    if not result.ok:
        return None
    return result.stdout.strip() or None


def runtime_doctor(settings: Settings, timeout: int = 90) -> Tuple[Optional[Dict[str, Any]], ExecResult]:
    """Ask claude-seo's runtime for readiness without changing anything."""
    runtime = require_root(settings) / RUNTIME_RELATIVE
    result = execute(
        [settings.python, str(runtime), "doctor", "--json"],
        cwd=settings.workdir,
        env=settings.child_environment(),
        timeout=timeout,
    )
    if result.spawn_error:
        return None, result
    try:
        payload = json.loads(result.stdout)
    except ValueError:
        return None, result
    return (payload if isinstance(payload, dict) else None), result


def require_ready(settings: Settings) -> Dict[str, Any]:
    """Refuse to run a bundled script until the managed runtime reports ready."""
    status, result = runtime_doctor(settings)
    if status is None:
        detail = result.stderr_tail() or result.stdout[:400] or result.spawn_error or ""
        raise ToolError(
            "claude-seo's runtime could not be asked whether it is ready"
            + (f":\n{detail}" if detail else ".")
            + f"\nInterpreter: {settings.python}. Check the --python argument in Settings."
        )
    if not status.get("ready"):
        reasons = status.get("reasons") or ["the managed environment is missing"]
        raise ToolError(
            "The claude-seo runtime is not ready: "
            + "; ".join(str(reason) for reason in reasons)
            + ".\nCall seo_setup once to create the isolated environment (it installs "
            "claude-seo's requirements into a virtual environment; nothing is installed globally)."
        )
    return status


def run_script(
    settings: Settings,
    script: str,
    arguments: Sequence[str],
    timeout: int,
    extension: Optional[str] = None,
) -> ExecResult:
    """Run one allowlisted script through claude-seo's own launcher.

    ``runtime.py run`` enforces the script allowlist, the managed interpreter and
    the Playwright browser directory, so the bridge never invokes a bundled
    script with a bare interpreter. Readiness is checked first so a missing
    environment is reported as a setup task instead of a bare exit code.
    """
    require_ready(settings)
    runtime = require_root(settings) / RUNTIME_RELATIVE
    argv: List[str] = [settings.python, str(runtime), "run"]
    if extension:
        argv.extend(["--extension", extension])
    argv.append(script)
    argv.extend(arguments)
    return execute(argv, cwd=settings.workdir, env=settings.child_environment(), timeout=timeout)


def run_setup(settings: Settings, install_browser: bool, timeout: int) -> ExecResult:
    """Create or refresh claude-seo's isolated environment (pip + optional Chromium)."""
    runtime = require_root(settings) / RUNTIME_RELATIVE
    argv: List[str] = [settings.python, str(runtime), "setup"]
    if not install_browser:
        argv.append("--skip-browser")
    return execute(argv, cwd=settings.workdir, env=settings.child_environment(), timeout=timeout)


def plugin_summary(settings: Settings) -> Dict[str, Any]:
    """Static facts about this package, used by the doctor result."""
    references = sorted((PLUGIN_DIR / "skills" / "claude-seo" / "references").glob("*.md"))
    return {
        "pluginVersion": read_plugin_version(),
        "bridgePython": "%d.%d.%d" % sys.version_info[:3],
        "workdir": str(settings.workdir),
        "dataDir": settings.data_dir,
        "interpreter": settings.python,
        "referenceCount": len(references),
        "defaultTimeoutSeconds": settings.default_timeout,
    }


def read_plugin_version() -> str:
    """The version declared beside this module, or ``unknown``."""
    try:
        manifest = json.loads((PLUGIN_DIR / "tool-plugin.json").read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return "unknown"
    version = manifest.get("version")
    return version if isinstance(version, str) else "unknown"
