#!/usr/bin/env python3
"""Aworkit tool plugin: an FFmpeg bridge.

A real MCP server over standard input/output that exposes FFmpeg and FFprobe as
structured tools. The model coordinates and reviews; FFmpeg does the encoding.
No command is ever built by string concatenation or run through a shell: every
invocation is an explicit argv list.

Targets FFmpeg 9.0.x (current stable, released 2026-09-18) and stays compatible
with 6.1 and newer: it uses only long-stable options and reports the installed
version through `ffmpeg_doctor`.

Locating FFmpeg - any one is enough. The executable is looked up in this order,
and `ffmpeg_doctor` reports which one was used:

  1. `--ffmpeg` / `--ffprobe`   an absolute path, or a command name. This is
     where you specify the location of your FFmpeg executables: Settings ->
     Tool Plugins -> FFmpeg media tools, edit the Arguments list (one argument
     per line) and put the executable path after `--ffmpeg` / `--ffprobe`.
  2. `FFMPEG_PATH` / `FFPROBE_PATH` environment variables holding those paths.
  3. `ffmpeg` / `ffprobe` found on PATH.
  4. Common install folders (C:\ffmpeg\bin, Scoop, Chocolatey, WinGet links,
     Program Files, Homebrew, /usr/bin, /usr/local/bin, /snap/bin), so a normal
     install works without touching PATH.

Configuration (all optional, editable in the plugin's settings):

  --ffmpeg PATH     ffmpeg executable name or path (default `ffmpeg`, resolved as above)
  --ffprobe PATH    ffprobe executable name or path (default `ffprobe`, resolved as above)
  --workdir PATH    base for relative input/output paths (default: process cwd)
  --timeout SECONDS per-invocation default (default: 300, max 3600)

Diagnostics go to standard error; every byte on standard output is JSON-RPC.
"""

from __future__ import annotations

import argparse
import fnmatch
import json
import math
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
from typing import Any

PROTOCOL_VERSION = "2024-11-05"
SERVER_NAME = "ffmpeg-bridge"
SERVER_VERSION = "1.1.0"
DEFAULT_TIMEOUT = 300.0
MAXIMUM_TIMEOUT = 3600.0
MAX_ARGUMENTS = 256
MAX_ARGUMENT_BYTES = 4096
MAX_SAMPLE_FRAMES = 16
DEFAULT_SAMPLE_COUNT = 8
MAX_SAMPLE_TIMESTAMPS = 64
DEFAULT_MAX_WIDTH = 720
SAFE_ZONE_OVERLAYS = ("none", "tiktok_9x16", "reels_9x16")
# (top, bottom, right) danger-zone ratios for a 9:16 frame.
SAFE_ZONE_RATIOS = {
    "tiktok_9x16": (0.10, 0.25, 0.15),
    "reels_9x16": (0.10, 0.20, 0.15),
}
CONTACT_SHEET_COLUMNS = 4
CONTACT_SHEET_TILE_WIDTH = 480

VIDEO_CODECS = {
    "copy",
    "libx264",
    "libx265",
    "libvpx-vp9",
    "libsvtav1",
    "h264_nvenc",
    "hevc_nvenc",
    "h264_qsv",
    "hevc_qsv",
    "h264_videotoolbox",
    "hevc_videotoolbox",
    "h264_vaapi",
}
AUDIO_CODECS = {
    "copy",
    "aac",
    "libmp3lame",
    "libopus",
    "libvorbis",
    "flac",
    "pcm_s16le",
    "pcm_s24le",
}
PRESETS = {
    "ultrafast",
    "superfast",
    "veryfast",
    "faster",
    "fast",
    "medium",
    "slow",
    "slower",
    "veryslow",
}
FIT_MODES = {"stretch", "pad", "crop"}
AUDIO_FORMATS = {
    "mp3": ("libmp3lame", "mp3"),
    "aac": ("aac", "m4a"),
    "m4a": ("aac", "m4a"),
    "wav": ("pcm_s16le", "wav"),
    "flac": ("flac", "flac"),
    "opus": ("libopus", "opus"),
    "ogg": ("libvorbis", "ogg"),
}
# A per-codec default when the caller does not choose a quality value.
DEFAULT_CRF = {
    "libx264": 23,
    "libx265": 28,
    "libvpx-vp9": 31,
    "libsvtav1": 30,
}


class BridgeError(Exception):
    """A failure reported to the model as an MCP error result, never a crash."""

    def __init__(self, message: str, fix: str | None = None):
        super().__init__(message)
        self.fix = fix


def _clean_path(path: str) -> str:
    """Strip the Windows extended-length prefix from a path string.

    Canonical Windows paths can carry a `\\?\\` (or `\\?\\UNC\\`) namespace
    prefix. Both forms name the same file, but ffmpeg, other tools and humans
    all prefer the ordinary form, so every path this bridge reports or passes
    on is cleaned first. Only those two Windows prefixes are rewritten, and
    only at the string boundary.
    """
    if isinstance(path, str):
        if path.startswith("\\\\?\\UNC\\"):
            return "\\\\" + path[8:]
        if path.startswith("\\\\?\\"):
            return path[4:]
    return path


def _well_known_directories(environ) -> list[str]:
    """Folders where FFmpeg is commonly installed without being on PATH."""
    folders: list[str] = []
    if os.name == "nt":
        drive = environ.get("SystemDrive") or "C:"
        folders.append(drive + os.sep + os.path.join("ffmpeg", "bin"))
        for variable in ("ProgramFiles", "ProgramFiles(x86)"):
            base = environ.get(variable)
            if base:
                folders.append(os.path.join(base, "ffmpeg", "bin"))
        local = environ.get("LOCALAPPDATA")
        if local:
            folders.append(os.path.join(local, "Microsoft", "WinGet", "Links"))
        user = environ.get("USERPROFILE")
        if user:
            folders.append(os.path.join(user, "scoop", "shims"))
        program_data = environ.get("ProgramData")
        if program_data:
            folders.append(os.path.join(program_data, "chocolatey", "bin"))
    else:
        folders += ["/usr/bin", "/usr/local/bin", "/opt/homebrew/bin", "/opt/local/bin", "/snap/bin"]
    return [folder for folder in folders if folder]


def _executable_names(name: str) -> list[str]:
    """File names to try for a bare command inside a folder, per platform."""
    if os.name != "nt" or os.path.splitext(name)[1]:
        return [name]
    return [name + extension for extension in (".exe", ".bat", ".cmd", "")]


def resolve_executable(value, *, env_name, default_name, environ=None, which=None, extra_dirs=()):
    """Resolve one configured executable to ``(path, source)``.

    `value` is whatever the user configured (the `--ffmpeg`/`--ffprobe`
    argument). An explicit path is used exactly as given. A bare command name is
    resolved through the matching `FFMPEG_PATH`/`FFPROBE_PATH` environment
    variable, then PATH, then the well-known install folders, so FFmpeg never
    has to be added to PATH. ``path`` is ``None`` when nothing was found;
    ``source`` names where it was resolved (or what was tried), for
    `ffmpeg_doctor` and for error messages.
    """
    environ = os.environ if environ is None else environ
    which = shutil.which if which is None else which

    def existing(candidate: str) -> str | None:
        candidate = _clean_path(os.path.expanduser(str(candidate)))
        return candidate if candidate and os.path.isfile(candidate) else None

    configured = str(value or "").strip()
    separators = [separator for separator in (os.sep, os.altsep) if separator]
    looks_like_path = (
        os.path.isabs(configured)
        or any(separator in configured for separator in separators)
        or configured.startswith("\\\\")
    )
    if looks_like_path:
        found = existing(configured)
        return (found, "argument") if found else (None, "argument")

    # An environment override outranks the bare default command name, so
    # setting FFMPEG_PATH is enough even though the package ships
    # `--ffmpeg ffmpeg`.
    override = str(environ.get(env_name) or "").strip()
    if override:
        found = existing(override)
        if not found:
            resolved = which(override)
            found = _clean_path(resolved) if resolved else None
        if found:
            return found, f"environment {env_name}"

    name = configured or default_name
    resolved = which(name)
    if resolved:
        return _clean_path(resolved), "PATH"
    for directory in (*extra_dirs, *_well_known_directories(environ)):
        for candidate in _executable_names(name):
            found = existing(os.path.join(directory, candidate))
            if found:
                return found, f"well-known folder {directory}"
    return None, "unresolved"


def tool_definitions() -> list[dict]:
    path = {"type": "string", "description": "Media file path (absolute, or relative to the plugin working directory)."}
    overwrite = {"type": "boolean", "description": "Replace the output if it already exists. Default false. The input is never overwritten."}
    timeout = {"type": "integer", "minimum": 5, "maximum": int(MAXIMUM_TIMEOUT), "description": "Seconds before the job is stopped."}
    return [
        {
            "name": "ffmpeg_doctor",
            "description": "Report the installed FFmpeg and FFprobe versions, the configured executable paths, and whether the common encoders (libx264, libx265, AAC, libmp3lame, libopus, libvpx-vp9, libsvtav1, NVENC) are present. Read-only: use it first when FFmpeg may be missing.",
            "inputSchema": {"type": "object", "additionalProperties": False, "properties": {}},
            "annotations": {"readOnlyHint": True, "destructiveHint": False},
        },
        {
            "name": "ffmpeg_probe",
            "description": "Inspect a media file with ffprobe: container, duration, bit rate, and every stream (codec, resolution, frame rate, sample rate, channels) with tags. Read-only.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": False,
                "properties": {
                    "input": path,
                    "include_raw": {"type": "boolean", "description": "Include the complete ffprobe JSON as well as the summary. Default false."},
                },
                "required": ["input"],
            },
            "annotations": {"readOnlyHint": True, "destructiveHint": False},
        },
        {
            "name": "ffmpeg_sample_frames",
            "description": "Extract evenly spaced frames (merged with optional requested timestamps) from a video and optionally render a labeled contact-sheet grid with per-tile timestamp burn-in and semi-transparent 9:16 safe-zone overlays. Creates images; never modifies or overwrites the input video.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": False,
                "properties": {
                    "input_path": {"type": "string", "description": "Video file to sample. Never modified or overwritten."},
                    "output_dir": {"type": "string", "description": "Destination folder for the extracted frames and contact sheet. Created if missing."},
                    "count": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_SAMPLE_FRAMES,
                        "description": f"Number of evenly spaced frames to sample (default {DEFAULT_SAMPLE_COUNT}, maximum {MAX_SAMPLE_FRAMES}).",
                    },
                    "timestamps": {
                        "type": "array",
                        "items": {"type": "number"},
                        "maxItems": MAX_SAMPLE_TIMESTAMPS,
                        "description": "Additional timestamps in seconds, merged, deduplicated and sorted with the evenly spaced frames and clamped inside the video duration.",
                    },
                    "contact_sheet": {"type": "boolean", "description": "Render a labeled contact-sheet grid with timestamp burn-in on each tile. Default true."},
                    "safe_zone_overlay": {
                        "type": "string",
                        "enum": list(SAFE_ZONE_OVERLAYS),
                        "description": "Semi-transparent danger-zone margins for 9:16 video drawn onto the contact sheet only (never onto individual frames or the source video). Default none.",
                    },
                    "max_width": {
                        "type": "integer",
                        "minimum": 16,
                        "maximum": 7680,
                        "description": f"Width in pixels of each extracted frame, preserving aspect ratio (default {DEFAULT_MAX_WIDTH}).",
                    },
                },
                "required": ["input_path", "output_dir"],
            },
            "annotations": {"readOnlyHint": False, "destructiveHint": False},
        },
        {
            "name": "ffmpeg_qc_probe",
            "description": "Run deterministic technical quality control on a video: exact stream specs and tags from ffprobe, plus a single-pass FFmpeg filter graph (ebur128 peak=true, blackdetect, freezedetect) for integrated LUFS, true peak, black intervals and freeze intervals. Checks optional thresholds and metadata-leak patterns across container and all stream tags. Read-only.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": False,
                "properties": {
                    "input_path": {"type": "string", "description": "Video file to inspect. Read-only; never modified."},
                    "expected_width": {"type": "integer", "minimum": 1, "maximum": 7680, "description": "Fail when the video width differs from this value."},
                    "expected_height": {"type": "integer", "minimum": 1, "maximum": 7680, "description": "Fail when the video height differs from this value."},
                    "expected_fps": {"type": "number", "exclusiveMinimum": 0, "maximum": 240, "description": "Fail when the frame rate differs from this value by more than 0.05 fps."},
                    "target_lufs": {"type": "number", "description": "Target EBU R128 integrated loudness in LUFS."},
                    "lufs_tolerance": {"type": "number", "exclusiveMinimum": 0, "description": "Allowed deviation from target_lufs in LU. Default 1.0 when target_lufs is set."},
                    "max_true_peak_dbtp": {"type": "number", "description": "Fail when true peak (dBTP) exceeds this value."},
                    "black_min_duration": {"type": "number", "exclusiveMinimum": 0, "description": "Fail when any detected black interval lasts at least this many seconds."},
                    "freeze_min_duration": {"type": "number", "exclusiveMinimum": 0, "description": "Fail when any detected frozen interval lasts at least this many seconds."},
                    "forbid_metadata_patterns": {
                        "type": "array",
                        "items": {"type": "string", "minLength": 1, "maxLength": 256},
                        "maxItems": MAX_SAMPLE_TIMESTAMPS,
                        "description": "Tag names or patterns to reject in container and stream metadata. Patterns with * or ? use case-insensitive glob matching; otherwise a case-insensitive substring match against the tag key or value.",
                    },
                },
                "required": ["input_path"],
            },
            "annotations": {"readOnlyHint": True, "destructiveHint": False},
        },
        {
            "name": "ffmpeg_convert",
            "description": "Transcode one media file to another codec, container, resolution or frame rate. Creates the output; never modifies the input.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": False,
                "properties": {
                    "input": path,
                    "output": path,
                    "video_codec": {"type": "string", "enum": sorted(VIDEO_CODECS), "description": "Video codec. Default libx264. `copy` remuxes the existing video stream."},
                    "audio_codec": {"type": "string", "enum": sorted(AUDIO_CODECS), "description": "Audio codec. Default aac. `copy` remuxes the existing audio stream."},
                    "crf": {"type": "integer", "minimum": 0, "maximum": 63, "description": "Quality for CRF-based encoders (lower is better/larger). Defaults per codec: x264 23, x265 28, VP9 31, AV1 30."},
                    "preset": {"type": "string", "enum": sorted(PRESETS), "description": "Encoder speed/efficiency preset for x264/x265. Default medium."},
                    "video_bitrate": {"type": "string", "description": "Target video bit rate such as `4M`. Replaces CRF when given."},
                    "resolution": {"type": "string", "description": "Target size such as `1920x1080`. Both values must be even for H.264/H.265."},
                    "fit": {"type": "string", "enum": sorted(FIT_MODES), "description": "How to reach the target size: pad (letterbox, default), crop (fill and cut), stretch (distort)."},
                    "fps": {"type": "number", "minimum": 1, "maximum": 240, "description": "Output frame rate."},
                    "audio_bitrate": {"type": "string", "description": "Audio bit rate such as `192k`."},
                    "sample_rate": {"type": "integer", "description": "Output audio sample rate in Hz, for example 48000."},
                    "channels": {"type": "integer", "enum": [1, 2], "description": "Output audio channels: 1 mono, 2 stereo."},
                    "start": {"type": "string", "description": "Optional start time (`HH:MM:SS`, `MM:SS`, or seconds) to convert only a section."},
                    "duration": {"type": "string", "description": "Optional duration to convert, required together with start for a bounded section."},
                    "faststart": {"type": "boolean", "description": "For MP4/MOV, move the index to the front for streaming. Default true."},
                    "strip_metadata": {"type": "boolean", "description": "Drop all metadata instead of copying it from the input. Default false."},
                    "overwrite": overwrite,
                    "timeout_seconds": timeout,
                },
                "required": ["input", "output"],
            },
            "annotations": {"readOnlyHint": False, "destructiveHint": False},
        },
        {
            "name": "ffmpeg_trim",
            "description": "Cut one segment out of a media file. `copy` mode is fast and keyframe-aligned; `encode` mode is frame-accurate. Creates a new file.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": False,
                "properties": {
                    "input": path,
                    "output": path,
                    "start": {"type": "string", "description": "Start time (`HH:MM:SS`, `MM:SS`, or seconds)."},
                    "duration": {"type": "string", "description": "Length to keep. Provide duration or end."},
                    "end": {"type": "string", "description": "End time; the segment ends here. Provide duration or end."},
                    "mode": {"type": "string", "enum": ["copy", "encode"], "description": "copy (default, fast) or encode (frame-accurate)."},
                    "crf": {"type": "integer", "minimum": 0, "maximum": 51, "description": "Quality for encode mode. Default 20."},
                    "overwrite": overwrite,
                    "timeout_seconds": timeout,
                },
                "required": ["input", "output", "start"],
            },
            "annotations": {"readOnlyHint": False, "destructiveHint": False},
        },
        {
            "name": "ffmpeg_extract_audio",
            "description": "Extract or convert the audio track of a media file to mp3, aac/m4a, wav, flac, opus or ogg. Creates a new audio file.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": False,
                "properties": {
                    "input": path,
                    "output": path,
                    "format": {"type": "string", "enum": sorted(AUDIO_FORMATS), "description": "Target audio format. Default mp3."},
                    "bitrate": {"type": "string", "description": "Bit rate for lossy formats such as `192k`. Default 192k."},
                    "sample_rate": {"type": "integer", "description": "Output sample rate in Hz, for example 48000."},
                    "channels": {"type": "integer", "enum": [1, 2], "description": "1 mono, 2 stereo."},
                    "normalize": {"type": "boolean", "description": "Apply EBU R128 loudness normalisation (loudnorm). Default false."},
                    "overwrite": overwrite,
                    "timeout_seconds": timeout,
                },
                "required": ["input", "output"],
            },
            "annotations": {"readOnlyHint": False, "destructiveHint": False},
        },
        {
            "name": "ffmpeg_thumbnail",
            "description": "Write one still image from a video at a chosen timestamp (png, jpg or webp). Read-only with respect to the video; creates the image.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": False,
                "properties": {
                    "input": path,
                    "output": path,
                    "timestamp": {"type": "string", "description": "Where to take the frame (`00:00:05`, `5`, `50%`). Default 00:00:01."},
                    "width": {"type": "integer", "minimum": 0, "maximum": 7680, "description": "Scale to this width, keeping aspect ratio. 0 keeps the source size. Default 0."},
                    "quality": {"type": "integer", "minimum": 1, "maximum": 31, "description": "JPEG/WebP quality scale (lower is better). Default 2."},
                    "overwrite": overwrite,
                    "timeout_seconds": timeout,
                },
                "required": ["input", "output"],
            },
            "annotations": {"readOnlyHint": False, "destructiveHint": False},
        },
        {
            "name": "ffmpeg_gif",
            "description": "Turn a section of a video into a looping GIF using a generated colour palette (two-pass, good quality and small size). Creates the GIF.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": False,
                "properties": {
                    "input": path,
                    "output": path,
                    "start": {"type": "string", "description": "Start time. Default 0."},
                    "duration": {"type": "string", "description": "GIF length. Default 3 seconds."},
                    "fps": {"type": "integer", "minimum": 1, "maximum": 50, "description": "Frames per second. Default 12."},
                    "width": {"type": "integer", "minimum": 16, "maximum": 1920, "description": "Output width in pixels, keeping aspect ratio. Default 480."},
                    "loop": {"type": "boolean", "description": "Loop forever. Default true."},
                    "overwrite": overwrite,
                    "timeout_seconds": timeout,
                },
                "required": ["input", "output"],
            },
            "annotations": {"readOnlyHint": False, "destructiveHint": False},
        },
        {
            "name": "ffmpeg_run",
            "description": "Advanced escape hatch: run ffmpeg with an explicit argument list for an operation no other tool covers. Use the structured tools first. The input is not protected here, so this call can overwrite files.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": False,
                "properties": {
                    "args": {
                        "type": "array",
                        "items": {"type": "string"},
                        "minItems": 1,
                        "maxItems": MAX_ARGUMENTS,
                        "description": "Arguments passed to ffmpeg exactly as given, for example [\"-i\",\"in.mp4\",\"-vf\",\"hflip\",\"out.mp4\"].",
                    },
                    "overwrite": {"type": "boolean", "description": "Add -y so existing outputs are replaced. Default false adds -n and fails instead."},
                    "timeout_seconds": timeout,
                },
                "required": ["args"],
            },
            "annotations": {"readOnlyHint": False, "destructiveHint": True},
        },
    ]


def _text(value: Any) -> str:
    return json.dumps(value, indent=2, ensure_ascii=False, sort_keys=True)


class Bridge:
    def __init__(self, ffmpeg: str, ffprobe: str, workdir: str, timeout: float):
        self.ffmpeg_path, self.ffmpeg_source = resolve_executable(
            ffmpeg, env_name="FFMPEG_PATH", default_name="ffmpeg"
        )
        self.ffprobe_path, self.ffprobe_source = resolve_executable(
            ffprobe, env_name="FFPROBE_PATH", default_name="ffprobe"
        )
        # When resolution fails, keep the configured value so the error names
        # the binary the user recognizes instead of a guessed path.
        self.ffmpeg = self.ffmpeg_path or _clean_path(ffmpeg) or "ffmpeg"
        self.ffprobe = self.ffprobe_path or _clean_path(ffprobe) or "ffprobe"
        self.workdir = _clean_path(os.path.abspath(os.path.expanduser(workdir or os.getcwd())))
        self.timeout = timeout

    # ---- process helpers ------------------------------------------------

    def _resolve(self, value: str, *, must_exist: bool) -> str:
        if not isinstance(value, str) or not value.strip():
            raise BridgeError("A file path is required.")
        path = os.path.expanduser(value)
        if not os.path.isabs(path):
            path = os.path.join(self.workdir, path)
        path = _clean_path(os.path.normpath(path))
        if "\0" in path:
            raise BridgeError("A file path contained a NUL character.")
        if must_exist and not os.path.isfile(path):
            raise BridgeError(
                f"Input file not found: {path}",
                "Check the path. Relative paths resolve against the plugin working directory.",
            )
        return path

    def _run(self, executable: str, argv: list[str], timeout: float | None) -> tuple[str, str]:
        command = [executable, *argv]
        # Relative paths inside ffmpeg_run resolve against the configured
        # working directory, matching the structured tools' path resolution.
        working_directory = self.workdir if os.path.isdir(self.workdir) else None
        try:
            completed = subprocess.run(  # noqa: S603 - argv list, never a shell
                command,
                stdin=subprocess.DEVNULL,
                capture_output=True,
                text=True,
                timeout=timeout or self.timeout,
                cwd=working_directory,
            )
        except FileNotFoundError as error:
            raise BridgeError(
                f"{os.path.basename(executable)} was not found ({error}).",
                "Install FFmpeg, or specify its location: Settings -> Tool Plugins -> FFmpeg media "
                "tools, edit Arguments (one argument per line) and put the executable path after "
                "--ffmpeg and --ffprobe; or set the FFMPEG_PATH and FFPROBE_PATH environment variables.",
            ) from error
        except subprocess.TimeoutExpired as error:
            raise BridgeError(
                f"{os.path.basename(executable)} did not finish within {int(timeout or self.timeout)} seconds.",
                "Simplify the job, raise timeout_seconds, or check that the input is not a stalled stream.",
            ) from error
        if completed.returncode != 0:
            tail = "\n".join((completed.stderr or "").strip().splitlines()[-8:])
            raise BridgeError(
                f"{os.path.basename(executable)} exited with status {completed.returncode}.",
                tail or "No diagnostic output was produced.",
            )
        return completed.stdout or "", completed.stderr or ""

    def _guard_output(self, input_path: str, output_path: str, overwrite: bool) -> str:
        output = self._resolve(output_path, must_exist=False)
        if os.path.abspath(output) == os.path.abspath(input_path):
            raise BridgeError(
                "The output would overwrite the input file.",
                "Choose a different output path; the input is never modified.",
            )
        if os.path.exists(output) and not overwrite:
            raise BridgeError(
                f"Output already exists: {output}",
                "Pass overwrite: true or choose another name.",
            )
        parent = os.path.dirname(output)
        if parent and not os.path.isdir(parent):
            raise BridgeError(f"Output folder does not exist: {parent}", "Create it or choose another path.")
        return output

    def _probe_json(self, path: str) -> dict:
        stdout, _ = self._run(
            self.ffprobe,
            ["-v", "error", "-print_format", "json", "-show_format", "-show_streams", path],
            None,
        )
        try:
            return json.loads(stdout or "{}")
        except json.JSONDecodeError as error:
            raise BridgeError("ffprobe did not return valid JSON.", str(error)) from error

    @staticmethod
    def _summarize(probe: dict) -> dict:
        fmt = probe.get("format") or {}
        streams = []
        for stream in probe.get("streams") or []:
            entry = {
                "index": stream.get("index"),
                "type": stream.get("codec_type"),
                "codec": stream.get("codec_name"),
            }
            if stream.get("codec_type") == "video":
                entry["size"] = f"{stream.get('width')}x{stream.get('height')}"
                entry["frame_rate"] = stream.get("r_frame_rate")
                entry["pixel_format"] = stream.get("pix_fmt")
            if stream.get("codec_type") == "audio":
                entry["sample_rate"] = stream.get("sample_rate")
                entry["channels"] = stream.get("channels")
            if stream.get("duration"):
                entry["duration"] = stream.get("duration")
            streams.append(entry)
        summary = {
            "format": fmt.get("format_name"),
            "duration": fmt.get("duration"),
            "size_bytes": _int_or_none(fmt.get("size")),
            "bit_rate": _int_or_none(fmt.get("bit_rate")),
            "streams": streams,
        }
        if fmt.get("tags"):
            summary["tags"] = fmt["tags"]
        return summary

    def _probe_summary(self, path: str) -> dict:
        try:
            return self._summarize(self._probe_json(path))
        except BridgeError as error:
            return {"probe_error": str(error)}

    # ---- basic ffmpeg argv builders ------------------------------------

    def _video_encoding(self, codec: str, arguments: dict) -> list[str]:
        args = ["-c:v", codec]
        if codec == "copy":
            return args
        if codec.startswith(("libx264", "libx265")):
            args += ["-preset", str(arguments.get("preset") or "medium")]
        if arguments.get("video_bitrate"):
            args += ["-b:v", str(arguments["video_bitrate"])]
        elif codec in DEFAULT_CRF or arguments.get("crf") is not None:
            crf = arguments.get("crf")
            if crf is None:
                crf = DEFAULT_CRF.get(codec)
            if crf is not None:
                args += ["-crf", str(int(crf))]
        if codec in {"libx264", "libx265", "h264_nvenc", "hevc_nvenc", "h264_qsv", "hevc_qsv", "h264_videotoolbox", "hevc_videotoolbox"}:
            args += ["-pix_fmt", "yuv420p"]
        return args

    def _video_filters(self, arguments: dict) -> list[str]:
        filters: list[str] = []
        resolution = arguments.get("resolution")
        if resolution:
            width, height = _parse_resolution(resolution)
            fit = arguments.get("fit") or "pad"
            if fit == "stretch":
                filters.append(f"scale={width}:{height}")
            elif fit == "crop":
                filters.append(
                    f"scale={width}:{height}:force_original_aspect_ratio=increase,crop={width}:{height}"
                )
            else:
                filters.append(
                    f"scale={width}:{height}:force_original_aspect_ratio=decrease,"
                    f"pad={width}:{height}:(ow-iw)/2:(oh-ih)/2"
                )
        fps = arguments.get("fps")
        if fps:
            filters.append(f"fps={fps}")
        return ["-vf", ",".join(filters)] if filters else []

    def _audio_encoding(self, codec: str, arguments: dict, *, default_bitrate: bool) -> list[str]:
        args = ["-c:a", codec]
        if codec == "copy":
            return args
        if default_bitrate and codec in {"aac", "libmp3lame", "libopus", "libvorbis"}:
            args += ["-b:a", str(arguments.get("audio_bitrate") or arguments.get("bitrate") or "192k")]
        elif arguments.get("audio_bitrate") or arguments.get("bitrate"):
            args += ["-b:a", str(arguments.get("audio_bitrate") or arguments["bitrate"])]
        return args

    def _container_flags(self, output: str, arguments: dict) -> list[str]:
        args = list(arguments.get("_extra_flags") or [])
        if arguments.get("strip_metadata"):
            args += ["-map_metadata", "-1"]
        else:
            args += ["-map_metadata", "0"]
        extension = os.path.splitext(output)[1].lower()
        if extension in {".mp4", ".m4v", ".mov"} and arguments.get("faststart", True):
            args += ["-movflags", "+faststart"]
        return args

    def _base(self, overwrite: bool) -> list[str]:
        return [self.ffmpeg, "-nostdin", "-hide_banner", "-loglevel", "error", "-y" if overwrite else "-n"]

    # ---- tools ----------------------------------------------------------

    def doctor(self) -> dict:
        version_output, _ = self._run(self.ffmpeg, ["-version"], 30)
        ffmpeg_version = version_output.splitlines()[0] if version_output else "unknown"
        probe_output, _ = self._run(self.ffprobe, ["-version"], 30)
        ffprobe_version = probe_output.splitlines()[0] if probe_output else "unknown"
        encoders_output, _ = self._run(self.ffmpeg, ["-hide_banner", "-encoders"], 30)
        wanted = [
            "libx264",
            "libx265",
            "aac",
            "libmp3lame",
            "libopus",
            "libvpx-vp9",
            "libsvtav1",
            "h264_nvenc",
            "hevc_nvenc",
        ]
        available = sorted(codec for codec in wanted if f" {codec} " in encoders_output)
        missing = sorted(codec for codec in wanted if codec not in available)
        return {
            "ffmpeg": ffmpeg_version,
            "ffprobe": ffprobe_version,
            "ffmpeg_path": self.ffmpeg_path or _clean_path(self.ffmpeg),
            "ffmpeg_source": self.ffmpeg_source,
            "ffprobe_path": self.ffprobe_path or _clean_path(self.ffprobe),
            "ffprobe_source": self.ffprobe_source,
            "workdir": self.workdir,
            "encoders_available": available,
            "encoders_missing": missing,
            "notes": "FFmpeg 9.0.x is current; this bridge uses long-stable options and works from 6.1 up. "
            "To use a different FFmpeg, set --ffmpeg/--ffprobe in this plugin's Arguments (Settings -> "
            "Tool Plugins -> FFmpeg media tools) or the FFMPEG_PATH/FFPROBE_PATH environment variables.",
        }

    def probe(self, arguments: dict) -> dict:
        path = self._resolve(arguments.get("input", ""), must_exist=True)
        probe = self._probe_json(path)
        result = {"path": path, "media": self._summarize(probe)}
        if arguments.get("include_raw"):
            result["raw"] = probe
        return result

    # ---- quality-control and frame-sampling tools -----------------------

    @staticmethod
    def _same_path(first: str, second: str) -> bool:
        return os.path.normcase(os.path.abspath(first)) == os.path.normcase(os.path.abspath(second))

    def _guard_artifact_path(self, input_path: str, output_path: str) -> str:
        if self._same_path(input_path, output_path):
            raise BridgeError(
                "The output would overwrite the input file.",
                "Choose a different output folder or file name; the input is never modified.",
            )
        if os.path.isdir(output_path):
            raise BridgeError(f"Output path is a directory: {output_path}", "Choose a file path, not a folder.")
        return output_path

    def _extract_frame(self, input_path: str, frame_path: str, timestamp: float, max_width: int) -> None:
        argv = [
            "-nostdin", "-hide_banner", "-loglevel", "error", "-y",
            "-ss", f"{timestamp:.3f}",
            "-i", input_path,
            "-frames:v", "1",
            "-vf", f"scale={max_width}:-2:flags=lanczos",
            "-q:v", "2",
            frame_path,
        ]
        self._run(self.ffmpeg, argv, self.timeout)

    def _render_contact_sheet(
        self,
        frames: list[dict],
        output_dir: str,
        contact_path: str,
        overlay: str,
        max_width: int,
    ) -> None:
        count = len(frames)
        columns = min(CONTACT_SHEET_COLUMNS, max(1, count))
        rows = int(math.ceil(count / columns))
        tile_width = max(16, min(max_width, CONTACT_SHEET_TILE_WIDTH))
        font_size = max(12, tile_width // 24)
        font = _find_font()
        font_option = f"fontfile={_filter_escape(font)}" if font else "font=Sans"
        try:
            with tempfile.TemporaryDirectory(prefix=".aworkit-sheet-", dir=output_dir) as temp_dir:
                for index, frame in enumerate(frames):
                    tile_path = os.path.join(temp_dir, f"tile_{index:03d}.png")
                    filters = [f"scale={tile_width}:-2:flags=lanczos"]
                    ratios = SAFE_ZONE_RATIOS.get(overlay)
                    if ratios:
                        top, bottom, right = ratios
                        filters.append(f"drawbox=x=0:y=0:w=iw:h=ih*{top:.2f}:color=red@0.25:t=fill")
                        filters.append(
                            f"drawbox=x=0:y=ih*{1.0 - bottom:.2f}:w=iw:h=ih*{bottom:.2f}:color=red@0.25:t=fill"
                        )
                        filters.append(
                            f"drawbox=x=iw*{1.0 - right:.2f}:y=0:w=iw*{right:.2f}:h=ih:color=red@0.25:t=fill"
                        )
                    label = _format_timecode(frame["timestampSec"])
                    filters.append(
                        f"drawtext={font_option}:text={_filter_escape(label)}:"
                        f"fontcolor=white:fontsize={font_size}:box=1:boxcolor=black@0.65:boxborderw=4:x=8:y=8"
                    )
                    argv = [
                        "-nostdin", "-hide_banner", "-loglevel", "error", "-y",
                        "-i", frame["path"],
                        "-vf", ",".join(filters),
                        "-frames:v", "1", "-update", "1",
                        tile_path,
                    ]
                    self._run(self.ffmpeg, argv, self.timeout)
                    if not os.path.isfile(tile_path):
                        raise BridgeError(
                            f"Failed to label the contact-sheet tile for {frame['timestampSec']}s.",
                            "Check that this FFmpeg build includes the drawtext filter and a usable font.",
                        )
                sequence = os.path.join(temp_dir, "tile_%03d.png")
                argv = [
                    "-nostdin", "-hide_banner", "-loglevel", "error", "-y",
                    "-framerate", "1", "-i", sequence,
                    "-vf", f"tile={columns}x{rows}:padding=4:margin=4:color=black",
                    "-frames:v", "1", "-update", "1",
                    contact_path,
                ]
                self._run(self.ffmpeg, argv, self.timeout)
        except OSError as error:
            raise BridgeError(
                "Could not create a temporary folder for the contact sheet.",
                str(error),
            ) from error

    def sample_frames(self, arguments: dict) -> dict:
        _reject_unknown_arguments(
            arguments,
            ("input_path", "output_dir", "count", "timestamps", "contact_sheet", "safe_zone_overlay", "max_width"),
        )
        input_path = self._resolve(arguments.get("input_path", ""), must_exist=True)
        output_dir_value = arguments.get("output_dir")
        if not isinstance(output_dir_value, str) or not output_dir_value.strip():
            raise BridgeError("`output_dir` is required.", "Provide the destination folder for the frames.")
        output_dir = self._resolve(output_dir_value, must_exist=False)
        if os.path.exists(output_dir) and not os.path.isdir(output_dir):
            raise BridgeError(
                f"Output directory is not a folder: {output_dir}",
                "Choose a folder path for output_dir.",
            )
        count = _optional_int(arguments, "count", DEFAULT_SAMPLE_COUNT, 1, MAX_SAMPLE_FRAMES)
        extra_timestamps = _parse_timestamps(arguments.get("timestamps"))
        contact_sheet = _optional_bool(arguments, "contact_sheet", True)
        overlay = arguments.get("safe_zone_overlay")
        if overlay is None:
            overlay = "none"
        if not isinstance(overlay, str) or overlay not in SAFE_ZONE_OVERLAYS:
            raise BridgeError(
                f"Unsupported safe_zone_overlay '{overlay}'.",
                f"Choose one of: {', '.join(SAFE_ZONE_OVERLAYS)}.",
            )
        max_width = _optional_int(arguments, "max_width", DEFAULT_MAX_WIDTH, 16, 7680)
        try:
            os.makedirs(output_dir, exist_ok=True)
        except OSError as error:
            raise BridgeError(f"Could not create output directory: {output_dir}", str(error)) from error

        probe = self._probe_json(input_path)
        video = _first_video_stream(probe)
        if video is None:
            raise BridgeError("The input has no video stream to sample.", "Provide a video file.")
        fmt = probe.get("format") or {}
        duration = _first_number(fmt.get("duration"), video.get("duration"))
        if duration is None or duration <= 0:
            raise BridgeError(
                "Could not determine the video duration.",
                "Probe the input with ffmpeg_probe and make sure it contains a decodable video stream.",
            )
        width = _int_or_none(video.get("width")) or 0
        height = _int_or_none(video.get("height")) or 0
        fps = (
            _parse_frame_rate(video.get("avg_frame_rate"))
            or _parse_frame_rate(video.get("r_frame_rate"))
            or 30.0
        )
        # Stay inside the last decodable frame so seeking never lands past EOF.
        epsilon = max(0.05, 1.5 / max(fps, 1.0))
        max_timestamp = max(0.0, duration - epsilon)
        chosen = [((index + 0.5) * duration / count) for index in range(count)]
        chosen.extend(extra_timestamps)
        timestamps = sorted(
            {round(min(max_timestamp, max(0.0, timestamp)), 3) for timestamp in chosen}
        )

        frames: list[dict] = []
        for index, timestamp in enumerate(timestamps):
            frame_path = os.path.join(output_dir, f"frame_{index:03d}.jpg")
            self._guard_artifact_path(input_path, frame_path)
            self._extract_frame(input_path, frame_path, timestamp, max_width)
            if not os.path.isfile(frame_path) or os.path.getsize(frame_path) == 0:
                raise BridgeError(
                    f"Could not extract a frame at {timestamp:.3f}s.",
                    "The timestamp may be past the end of the video; probe the duration first.",
                )
            frames.append({"timestampSec": timestamp, "path": frame_path})

        contact_sheet_path = None
        if contact_sheet:
            contact_sheet_path = os.path.join(output_dir, "contact_sheet.jpg")
            self._guard_artifact_path(input_path, contact_sheet_path)
            self._render_contact_sheet(frames, output_dir, contact_sheet_path, overlay, max_width)
            if not os.path.isfile(contact_sheet_path) or os.path.getsize(contact_sheet_path) == 0:
                raise BridgeError(
                    "The contact sheet was not produced.",
                    "Check that the frames were extracted and this FFmpeg build includes the tile filter.",
                )
        return {
            "frames": frames,
            "contactSheetPath": contact_sheet_path,
            "width": width,
            "height": height,
            "durationSec": round(duration, 3),
        }

    def qc_probe(self, arguments: dict) -> dict:
        _reject_unknown_arguments(
            arguments,
            (
                "input_path", "expected_width", "expected_height", "expected_fps",
                "target_lufs", "lufs_tolerance", "max_true_peak_dbtp",
                "black_min_duration", "freeze_min_duration", "forbid_metadata_patterns",
            ),
        )
        input_path = self._resolve(arguments.get("input_path", ""), must_exist=True)
        expected_width = _optional_int(arguments, "expected_width", None, 1, 7680)
        expected_height = _optional_int(arguments, "expected_height", None, 1, 7680)
        expected_fps = _optional_number(arguments, "expected_fps", exclusive_minimum=0, maximum=240)
        target_lufs = _optional_number(arguments, "target_lufs")
        lufs_tolerance = _optional_number(arguments, "lufs_tolerance", exclusive_minimum=0)
        max_true_peak = _optional_number(arguments, "max_true_peak_dbtp")
        black_min_duration = _optional_number(arguments, "black_min_duration", exclusive_minimum=0)
        freeze_min_duration = _optional_number(arguments, "freeze_min_duration", exclusive_minimum=0)
        patterns = _parse_metadata_patterns(arguments.get("forbid_metadata_patterns"))

        probe = self._probe_json(input_path)
        video = _first_video_stream(probe)
        if video is None:
            raise BridgeError("The input has no video stream.", "Use ffmpeg_probe for audio-only files.")
        fmt = probe.get("format") or {}
        duration = _first_number(fmt.get("duration"), video.get("duration"))
        fps = _parse_frame_rate(video.get("avg_frame_rate")) or _parse_frame_rate(video.get("r_frame_rate"))
        audio_stream = next(
            (stream for stream in probe.get("streams") or [] if stream.get("codec_type") == "audio"),
            None,
        )

        black_filter_d = 0.1
        if black_min_duration is not None:
            black_filter_d = max(0.01, min(0.1, black_min_duration))
        freeze_filter_d = 0.5
        if freeze_min_duration is not None:
            freeze_filter_d = max(0.01, min(0.5, freeze_min_duration))
        video_filter = (
            f"blackdetect=d={_filter_number(black_filter_d)}:pix_th=0.10,"
            f"freezedetect=n=-60dB:d={_filter_number(freeze_filter_d)}"
        )
        argv = [
            "-nostdin", "-hide_banner", "-nostats", "-loglevel", "info",
            "-i", input_path,
            "-map", "0:v:0",
            "-vf", video_filter,
        ]
        if audio_stream is not None:
            argv += ["-map", "0:a:0?", "-af", "ebur128=peak=true:framelog=quiet"]
        argv += ["-f", "null", "-"]
        _, stderr = self._run(self.ffmpeg, argv, self.timeout)

        black_intervals = _parse_black_intervals(stderr)
        freeze_intervals = _parse_freeze_intervals(stderr)
        integrated_lufs, true_peak_dbtp = _parse_ebur128(stderr)

        leaks = _metadata_leaks(probe, patterns)
        width = _int_or_none(video.get("width"))
        height = _int_or_none(video.get("height"))
        duration_sec = round(duration, 3) if duration is not None else None
        fps_value = round(fps, 3) if fps is not None else None
        integrated_value = _round_optional(integrated_lufs, 2)
        true_peak_value = _round_optional(true_peak_dbtp, 2)

        failures: list[str] = []
        if expected_width is not None and width != expected_width:
            failures.append(f"Video width {width} does not match expected_width {expected_width}.")
        if expected_height is not None and height != expected_height:
            failures.append(f"Video height {height} does not match expected_height {expected_height}.")
        if expected_fps is not None and fps is not None and abs(fps - expected_fps) > 0.05 + 1e-9:
            failures.append(
                f"Video fps {_format_number(fps)} does not match expected_fps "
                f"{_format_number(expected_fps)} (tolerance 0.05)."
            )
        if target_lufs is not None and integrated_value is not None:
            tolerance = lufs_tolerance if lufs_tolerance is not None else 1.0
            if abs(integrated_value - target_lufs) > tolerance + 1e-9:
                failures.append(
                    f"Integrated loudness {_format_number(integrated_value)} LUFS is outside target "
                    f"{_format_number(target_lufs)} +/- {_format_number(tolerance)} LUFS."
                )
        if max_true_peak is not None and true_peak_value is not None:
            if true_peak_value > max_true_peak + 1e-9:
                failures.append(
                    f"True peak {_format_number(true_peak_value)} dBTP exceeds "
                    f"max_true_peak_dbtp {_format_number(max_true_peak)} dBTP."
                )
        if black_min_duration is not None:
            for interval in black_intervals:
                if interval["durationSec"] >= black_min_duration - 1e-9:
                    failures.append(
                        f"Black interval {_format_number(interval['startSec'])}-"
                        f"{_format_number(interval['endSec'])}s "
                        f"({_format_number(interval['durationSec'])}s) meets black_min_duration "
                        f"{_format_number(black_min_duration)}s."
                    )
        if freeze_min_duration is not None:
            for interval in freeze_intervals:
                if interval["durationSec"] >= freeze_min_duration - 1e-9:
                    failures.append(
                        f"Freeze interval {_format_number(interval['startSec'])}-"
                        f"{_format_number(interval['endSec'])}s "
                        f"({_format_number(interval['durationSec'])}s) meets freeze_min_duration "
                        f"{_format_number(freeze_min_duration)}s."
                    )
        for leak in leaks:
            failures.append(
                f"Metadata leak in {leak['source']} tag '{leak['key']}'='{leak['value']}' "
                f"matched forbidden pattern '{leak['pattern']}'."
            )

        if audio_stream is None:
            audio = {
                "codec": None,
                "sampleRate": None,
                "channels": None,
                "integratedLufs": None,
                "truePeakDbtp": None,
            }
        else:
            audio = {
                "codec": audio_stream.get("codec_name"),
                "sampleRate": _int_or_none(audio_stream.get("sample_rate")),
                "channels": _int_or_none(audio_stream.get("channels")),
                "integratedLufs": integrated_value,
                "truePeakDbtp": true_peak_value,
            }
        return {
            "passed": not failures,
            "video": {
                "width": width,
                "height": height,
                "fps": fps_value,
                "codec": video.get("codec_name"),
                "pixFmt": video.get("pix_fmt"),
                "durationSec": duration_sec,
            },
            "audio": audio,
            "anomalies": {
                "blackIntervals": black_intervals,
                "freezeIntervals": freeze_intervals,
                "metadataLeaks": leaks,
            },
            "failures": failures,
        }


    def convert(self, arguments: dict) -> dict:
        input_path = self._resolve(arguments.get("input", ""), must_exist=True)
        video_codec = str(arguments.get("video_codec") or "libx264")
        audio_codec = str(arguments.get("audio_codec") or "aac")
        if video_codec not in VIDEO_CODECS:
            raise BridgeError(f"Unsupported video codec '{video_codec}'.", f"Choose one of: {', '.join(sorted(VIDEO_CODECS))}.")
        if audio_codec not in AUDIO_CODECS:
            raise BridgeError(f"Unsupported audio codec '{audio_codec}'.", f"Choose one of: {', '.join(sorted(AUDIO_CODECS))}.")
        if arguments.get("resolution"):
            _parse_resolution(arguments["resolution"])
        output = self._guard_output(input_path, arguments.get("output", ""), bool(arguments.get("overwrite")))
        argv = ["-i", input_path]
        if arguments.get("start"):
            argv = ["-ss", str(arguments["start"]), "-i", input_path]
        if arguments.get("duration"):
            if not arguments.get("start"):
                raise BridgeError("`duration` needs `start`.", "Add start, or drop duration to convert the whole file.")
            argv += ["-t", str(arguments["duration"])]
        filters = self._video_filters(arguments)
        if video_codec == "copy" and filters:
            raise BridgeError(
                "Video filters need re-encoding, but video_codec is `copy`.",
                "Use libx264 (or another encoder) when changing resolution or frame rate.",
            )
        argv += filters
        argv += self._video_encoding(video_codec, arguments)
        argv += self._audio_encoding(audio_codec, arguments, default_bitrate=True)
        if arguments.get("sample_rate"):
            argv += ["-ar", str(int(arguments["sample_rate"]))]
        if arguments.get("channels"):
            argv += ["-ac", str(int(arguments["channels"]))]
        argv += self._container_flags(output, arguments)
        argv += [output]
        self._run(*self._invocation(argv, arguments))
        return self._completion("convert", input_path, output, arguments)

    def trim(self, arguments: dict) -> dict:
        input_path = self._resolve(arguments.get("input", ""), must_exist=True)
        start = str(arguments.get("start") or "0")
        duration = arguments.get("duration")
        end = arguments.get("end")
        if duration and end:
            raise BridgeError("Provide either duration or end, not both.")
        if end and not _time_value(end) > _time_value(start):
            raise BridgeError("`end` must be later than `start`.")
        mode = str(arguments.get("mode") or "copy")
        if mode not in {"copy", "encode"}:
            raise BridgeError("`mode` must be copy or encode.")
        output = self._guard_output(input_path, arguments.get("output", ""), bool(arguments.get("overwrite")))
        argv = ["-ss", start, "-i", input_path]
        if duration:
            argv += ["-t", str(duration)]
        elif end:
            # `-ss` before `-i` rebases the output to zero, so `-to` would be
            # measured from the new zero. Convert the end time to a duration.
            duration_seconds = _time_value(str(end)) - _time_value(start)
            if duration_seconds <= 0:
                raise BridgeError("`end` must be later than `start`.")
            argv += ["-t", f"{duration_seconds:.3f}"]
        if mode == "copy":
            argv += ["-c", "copy", "-avoid_negative_ts", "make_zero"]
        else:
            argv += self._video_encoding("libx264", {"crf": arguments.get("crf", 20)})
            argv += self._audio_encoding("aac", {}, default_bitrate=True)
        argv += ["-map_metadata", "0"]
        if os.path.splitext(output)[1].lower() in {".mp4", ".m4v", ".mov"}:
            argv += ["-movflags", "+faststart"]
        argv += [output]
        self._run(*self._invocation(argv, arguments))
        return self._completion("trim", input_path, output, arguments)

    def extract_audio(self, arguments: dict) -> dict:
        input_path = self._resolve(arguments.get("input", ""), must_exist=True)
        audio_format = str(arguments.get("format") or "mp3")
        if audio_format not in AUDIO_FORMATS:
            raise BridgeError(f"Unsupported audio format '{audio_format}'.", f"Choose one of: {', '.join(sorted(AUDIO_FORMATS))}.")
        codec, _ = AUDIO_FORMATS[audio_format]
        output = self._guard_output(input_path, arguments.get("output", ""), bool(arguments.get("overwrite")))
        argv = ["-i", input_path, "-vn", "-c:a", codec]
        if codec in {"aac", "libmp3lame", "libopus", "libvorbis"}:
            argv += ["-b:a", str(arguments.get("bitrate") or "192k")]
        if arguments.get("sample_rate"):
            argv += ["-ar", str(int(arguments["sample_rate"]))]
        if arguments.get("channels"):
            argv += ["-ac", str(int(arguments["channels"]))]
        if arguments.get("normalize"):
            argv += ["-af", "loudnorm=I=-16:TP=-1.5:LRA=11"]
        argv += ["-map_metadata", "0", output]
        self._run(*self._invocation(argv, arguments))
        return self._completion("extract_audio", input_path, output, arguments)

    def thumbnail(self, arguments: dict) -> dict:
        input_path = self._resolve(arguments.get("input", ""), must_exist=True)
        output = self._guard_output(input_path, arguments.get("output", ""), bool(arguments.get("overwrite")))
        timestamp = str(arguments.get("timestamp") or "00:00:01")
        filters = []
        width = int(arguments.get("width") or 0)
        if width > 0:
            filters.append(f"scale={width}:-2")
        argv = ["-ss", timestamp, "-i", input_path, "-frames:v", "1"]
        if filters:
            argv += ["-vf", ",".join(filters)]
        if os.path.splitext(output)[1].lower() in {".jpg", ".jpeg", ".webp"}:
            argv += ["-q:v", str(int(arguments.get("quality") or 2))]
        argv += [output]
        self._run(*self._invocation(argv, arguments))
        return self._completion("thumbnail", input_path, output, arguments)

    def gif(self, arguments: dict) -> dict:
        input_path = self._resolve(arguments.get("input", ""), must_exist=True)
        output = self._guard_output(input_path, arguments.get("output", ""), bool(arguments.get("overwrite")))
        start = str(arguments.get("start") or "0")
        duration = str(arguments.get("duration") or "3")
        fps = int(arguments.get("fps") or 12)
        width = int(arguments.get("width") or 480)
        if width % 2 != 0:
            raise BridgeError("GIF width must be even.", "Use an even width such as 480.")
        palette = output + ".palette.png"
        base = ["-ss", start, "-t", duration, "-i", input_path]
        scale = f"fps={fps},scale={width}:-1:flags=lanczos"
        try:
            self._run(
                *self._invocation(
                    [*base, "-vf", f"{scale},palettegen=stats_mode=diff", "-update", "1", palette],
                    arguments,
                )
            )
            self._run(
                *self._invocation(
                    [
                        *base,
                        "-i",
                        palette,
                        "-lavfi",
                        f"{scale} [x]; [x][1:v] paletteuse=dither=bayer:bayer_scale=3",
                    ]
                    + (["-loop", "0"] if arguments.get("loop", True) else ["-loop", "-1"])
                    + [output],
                    arguments,
                )
            )
        finally:
            if os.path.exists(palette):
                try:
                    os.remove(palette)
                except OSError:
                    pass
        return self._completion("gif", input_path, output, arguments)

    def run(self, arguments: dict) -> dict:
        raw = arguments.get("args")
        if not isinstance(raw, list) or not raw:
            raise BridgeError("`args` must be a non-empty list of strings.")
        if len(raw) > MAX_ARGUMENTS:
            raise BridgeError(f"`args` is limited to {MAX_ARGUMENTS} entries.")
        argv: list[str] = []
        for value in raw:
            if not isinstance(value, str):
                raise BridgeError("Every entry in `args` must be a string.")
            if "\0" in value or len(value) > MAX_ARGUMENT_BYTES:
                raise BridgeError("An argument contained a NUL or exceeded the length bound.")
            argv.append(value)
        overwrite = bool(arguments.get("overwrite"))
        argv = ["-nostdin", "-hide_banner", "-y" if overwrite else "-n", *argv]
        self._run(*self._invocation(argv, arguments))
        return {
            "operation": "run",
            "status": "completed",
            "arguments": raw,
            "overwrite": overwrite,
            "note": "This tool ran ffmpeg directly; no output validation was performed.",
        }

    def _invocation(self, argv: list[str], arguments: dict):
        timeout = _timeout(arguments, self.timeout)
        return self.ffmpeg, argv, timeout

    def _completion(self, operation: str, input_path: str, output: str, arguments: dict) -> dict:
        result = {
            "operation": operation,
            "status": "completed",
            "input": input_path,
            "output": output,
            "size_bytes": os.path.getsize(output) if os.path.isfile(output) else None,
            "validation": self._probe_summary(output),
        }
        return result

    def call(self, name: str, arguments: dict) -> dict:
        if name == "ffmpeg_doctor":
            return self.doctor()
        if name == "ffmpeg_probe":
            return self.probe(arguments)
        if name == "ffmpeg_sample_frames":
            return self.sample_frames(arguments)
        if name == "ffmpeg_qc_probe":
            return self.qc_probe(arguments)
        if name == "ffmpeg_convert":
            return self.convert(arguments)
        if name == "ffmpeg_trim":
            return self.trim(arguments)
        if name == "ffmpeg_extract_audio":
            return self.extract_audio(arguments)
        if name == "ffmpeg_thumbnail":
            return self.thumbnail(arguments)
        if name == "ffmpeg_gif":
            return self.gif(arguments)
        if name == "ffmpeg_run":
            return self.run(arguments)
        raise BridgeError(f"Unknown tool '{name}'.")


# ---- small helpers ------------------------------------------------------


def _reject_unknown_arguments(arguments: dict, allowed: tuple[str, ...]) -> None:
    unknown = sorted(key for key in arguments if key not in allowed)
    if unknown:
        raise BridgeError(
            f"Unsupported argument(s): {', '.join(unknown)}.",
            f"Use only: {', '.join(allowed)}.",
        )


def _optional_bool(arguments: dict, name: str, default: bool) -> bool:
    value = arguments.get(name)
    if value is None:
        return default
    if not isinstance(value, bool):
        raise BridgeError(f"`{name}` must be a boolean.", f"Pass true or false for {name}.")
    return value


def _optional_int(
    arguments: dict,
    name: str,
    default: int | None,
    minimum: int | None = None,
    maximum: int | None = None,
) -> int | None:
    value = arguments.get(name)
    if value is None:
        return default
    if isinstance(value, bool) or not isinstance(value, int):
        raise BridgeError(f"`{name}` must be an integer.", f"Pass a whole number for {name}.")
    if minimum is not None and value < minimum:
        raise BridgeError(f"`{name}` must be at least {minimum}.", f"Use a value from {minimum} upward.")
    if maximum is not None and value > maximum:
        raise BridgeError(f"`{name}` must be at most {maximum}.", f"Use a value up to {maximum}.")
    return value


def _optional_number(
    arguments: dict,
    name: str,
    *,
    minimum: float | None = None,
    maximum: float | None = None,
    exclusive_minimum: float | None = None,
) -> float | None:
    value = arguments.get(name)
    if value is None:
        return None
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise BridgeError(f"`{name}` must be a number.", f"Pass a numeric value for {name}.")
    number = float(value)
    if not math.isfinite(number):
        raise BridgeError(f"`{name}` must be a finite number.")
    if exclusive_minimum is not None and number <= exclusive_minimum:
        raise BridgeError(f"`{name}` must be greater than {_format_number(exclusive_minimum)}.")
    if minimum is not None and number < minimum:
        raise BridgeError(f"`{name}` must be at least {_format_number(minimum)}.")
    if maximum is not None and number > maximum:
        raise BridgeError(f"`{name}` must be at most {_format_number(maximum)}.")
    return number


def _parse_timestamps(value: Any) -> list[float]:
    if value is None:
        return []
    if not isinstance(value, list):
        raise BridgeError("`timestamps` must be a list of numbers (seconds).")
    if len(value) > MAX_SAMPLE_TIMESTAMPS:
        raise BridgeError(f"`timestamps` is limited to {MAX_SAMPLE_TIMESTAMPS} entries.")
    timestamps: list[float] = []
    for entry in value:
        if isinstance(entry, bool) or not isinstance(entry, (int, float)):
            raise BridgeError("Every entry in `timestamps` must be a finite number of seconds.")
        number = float(entry)
        if not math.isfinite(number):
            raise BridgeError("Every entry in `timestamps` must be a finite number of seconds.")
        timestamps.append(number)
    return timestamps


def _parse_metadata_patterns(value: Any) -> list[str]:
    if value is None:
        return []
    if not isinstance(value, list):
        raise BridgeError("`forbid_metadata_patterns` must be a list of strings.")
    if len(value) > MAX_SAMPLE_TIMESTAMPS:
        raise BridgeError(f"`forbid_metadata_patterns` is limited to {MAX_SAMPLE_TIMESTAMPS} entries.")
    patterns: list[str] = []
    for entry in value:
        if not isinstance(entry, str) or not entry.strip():
            raise BridgeError("Every entry in `forbid_metadata_patterns` must be a non-empty string.")
        if len(entry) > 256:
            raise BridgeError("A `forbid_metadata_patterns` entry exceeds 256 characters.")
        patterns.append(entry.strip())
    return patterns


def _first_video_stream(probe: dict) -> dict | None:
    streams = [stream for stream in probe.get("streams") or [] if stream.get("codec_type") == "video"]
    for stream in streams:
        if not (stream.get("disposition") or {}).get("attached_pic"):
            return stream
    return streams[0] if streams else None


def _first_number(*values: Any) -> float | None:
    for value in values:
        if value is None or isinstance(value, bool):
            continue
        try:
            number = float(value)
        except (TypeError, ValueError):
            continue
        if math.isfinite(number):
            return number
    return None


def _parse_frame_rate(value: Any) -> float | None:
    if not value:
        return None
    text = str(value).strip()
    try:
        if "/" in text:
            numerator, denominator = text.split("/", 1)
            top, bottom = float(numerator), float(denominator)
            if bottom == 0:
                return None
            result = top / bottom
        else:
            result = float(text)
    except ValueError:
        return None
    if not math.isfinite(result) or result <= 0:
        return None
    return result


def _round_optional(value: float | None, digits: int) -> float | None:
    if value is None:
        return None
    number = float(value)
    if not math.isfinite(number):
        return None
    rounded = round(number, digits)
    return 0.0 if rounded == 0 else rounded


def _format_number(value: float) -> str:
    text = f"{float(value):.3f}".rstrip("0").rstrip(".")
    return "0" if text in ("", "-0") else text


def _filter_number(value: float) -> str:
    text = f"{float(value):.6f}".rstrip("0").rstrip(".")
    return "0" if text in ("", "-0") else text


def _filter_escape(value: str) -> str:
    escaped: list[str] = []
    for character in str(value):
        if character in "\\':,;[]":
            escaped.append("\\")
        escaped.append(character)
    return "".join(escaped)


def _format_timecode(seconds: float) -> str:
    total = max(0.0, float(seconds))
    hours = int(total // 3600)
    minutes = int((total % 3600) // 60)
    remainder = total % 60
    return f"{hours:02d}:{minutes:02d}:{remainder:06.3f}"


def _find_font() -> str | None:
    """Locate a TrueType font for drawtext without requiring fontconfig.

    FFMPEG_BRIDGE_FONT overrides the search. Common system font folders are
    covered on Windows, macOS and Linux; None lets drawtext fall back to the
    fontconfig family name.
    """
    direct: list[str] = []
    override = os.environ.get("FFMPEG_BRIDGE_FONT")
    if override:
        direct.append(override)
    if os.name == "nt":
        windir = os.environ.get("WINDIR") or "C:\\Windows"
        direct += [
            os.path.join(windir, "Fonts", name)
            for name in ("segoeui.ttf", "arial.ttf", "consola.ttf", "calibri.ttf")
        ]
    elif sys.platform == "darwin":
        direct += [
            "/System/Library/Fonts/Supplemental/Arial.ttf",
            "/System/Library/Fonts/Helvetica.ttc",
            "/Library/Fonts/Arial.ttf",
        ]
    else:
        direct += [
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
            "/usr/share/fonts/truetype/freefont/FreeSans.ttf",
            "/usr/share/fonts/TTF/DejaVuSans.ttf",
            "/usr/local/share/fonts/DejaVuSans.ttf",
        ]
    for candidate in direct:
        if candidate and os.path.isfile(candidate):
            return candidate
    if os.name != "nt" and sys.platform != "darwin":
        preferred = {
            "dejavusans.ttf",
            "liberationsans-regular.ttf",
            "freesans.ttf",
            "notosans-regular.ttf",
        }
        for root in ("/usr/share/fonts", "/usr/local/share/fonts"):
            if not os.path.isdir(root):
                continue
            for directory, _, files in os.walk(root):
                for name in sorted(files):
                    if name.lower() in preferred:
                        return os.path.join(directory, name)
    return None


def _parse_float_token(token: str) -> float | None:
    text = token.strip().lower()
    if not text or "inf" in text or "nan" in text:
        return None
    try:
        number = float(text)
    except ValueError:
        return None
    return number if math.isfinite(number) else None


def _parse_black_intervals(stderr: str) -> list[dict]:
    pattern = re.compile(
        r"black_start:\s*([0-9.]+)\s+black_end:\s*([0-9.]+)\s+black_duration:\s*([0-9.]+)"
    )
    intervals: list[dict] = []
    for match in pattern.finditer(stderr):
        start = round(float(match.group(1)), 3)
        end = round(float(match.group(2)), 3)
        duration = round(float(match.group(3)), 3)
        intervals.append({
            "startSec": 0.0 if start == 0 else start,
            "endSec": 0.0 if end == 0 else end,
            "durationSec": 0.0 if duration == 0 else duration,
        })
    intervals.sort(key=lambda item: (item["startSec"], item["endSec"], item["durationSec"]))
    return intervals


def _parse_freeze_intervals(stderr: str) -> list[dict]:
    starts = [
        float(match.group(1))
        for match in re.finditer(r"freeze_start:\s*([0-9.]+)", stderr)
    ]
    ends = [
        float(match.group(1))
        for match in re.finditer(r"freeze_end:\s*([0-9.]+)", stderr)
    ]
    durations = [
        float(match.group(1))
        for match in re.finditer(r"freeze_duration:\s*([0-9.]+)", stderr)
    ]
    intervals: list[dict] = []
    for index, start in enumerate(starts):
        if index < len(ends):
            end = ends[index]
        elif index < len(durations):
            end = start + durations[index]
        else:
            continue
        duration = durations[index] if index < len(durations) else max(0.0, end - start)
        rounded_start = round(start, 3)
        rounded_end = round(end, 3)
        rounded_duration = round(duration, 3)
        intervals.append({
            "startSec": 0.0 if rounded_start == 0 else rounded_start,
            "endSec": 0.0 if rounded_end == 0 else rounded_end,
            "durationSec": 0.0 if rounded_duration == 0 else rounded_duration,
        })
    intervals.sort(key=lambda item: (item["startSec"], item["endSec"], item["durationSec"]))
    return intervals


def _parse_ebur128(stderr: str) -> tuple[float | None, float | None]:
    summary_index = stderr.rfind("Summary:")
    section = stderr[summary_index:] if summary_index >= 0 else stderr
    integrated: float | None = None
    true_peak: float | None = None
    integrated_match = re.search(
        r"Integrated loudness:\s*\n\s*I:\s*([-+]?[0-9]*\.?[0-9]+|[-+]?inf)\s*LUFS",
        section,
        re.IGNORECASE,
    )
    if integrated_match:
        integrated = _parse_float_token(integrated_match.group(1))
    peak_match = re.search(
        r"True peak:\s*\n\s*Peak:\s*([-+]?[0-9]*\.?[0-9]+|[-+]?inf)\s*dBFS",
        section,
        re.IGNORECASE,
    )
    if peak_match:
        true_peak = _parse_float_token(peak_match.group(1))
    return integrated, true_peak


def _collect_metadata_tags(probe: dict) -> list[dict]:
    tags: list[dict] = []
    format_tags = (probe.get("format") or {}).get("tags") or {}
    for key, value in format_tags.items():
        if value is None:
            continue
        tags.append({"source": "container", "key": str(key), "value": str(value)})
    for stream in probe.get("streams") or []:
        index = stream.get("index")
        source = f"stream:{index}" if index is not None else "stream"
        stream_tags = stream.get("tags") or {}
        for key, value in stream_tags.items():
            if value is None:
                continue
            tags.append({"source": source, "key": str(key), "value": str(value)})
    tags.sort(key=lambda item: (item["source"], item["key"], item["value"]))
    return tags


def _metadata_match(pattern: str, key: str, value: str) -> bool:
    needle = pattern.casefold()
    key_folded = key.casefold()
    value_folded = value.casefold()
    if any(character in needle for character in "*?["):
        return fnmatch.fnmatchcase(key_folded, needle) or fnmatch.fnmatchcase(value_folded, needle)
    return needle in key_folded or needle in value_folded


def _metadata_leaks(probe: dict, patterns: list[str]) -> list[dict]:
    if not patterns:
        return []
    leaks: list[dict] = []
    seen: set[tuple[str, str, str, str]] = set()
    for tag in _collect_metadata_tags(probe):
        for pattern in patterns:
            if not _metadata_match(pattern, tag["key"], tag["value"]):
                continue
            identity = (tag["source"], tag["key"], tag["value"], pattern)
            if identity in seen:
                continue
            seen.add(identity)
            leaks.append({
                "source": tag["source"],
                "key": tag["key"],
                "value": tag["value"],
                "pattern": pattern,
            })
    leaks.sort(key=lambda item: (item["source"], item["key"], item["value"], item["pattern"]))
    return leaks


def _parse_resolution(value: str) -> tuple[int, int]:
    parts = str(value).lower().replace(" ", "").split("x")
    if len(parts) != 2 or not all(part.isdigit() for part in parts):
        raise BridgeError(f"Invalid resolution '{value}'.", "Use WIDTHxHEIGHT such as 1920x1080.")
    width, height = int(parts[0]), int(parts[1])
    if width < 2 or height < 2 or width > 7680 or height > 7680:
        raise BridgeError(f"Resolution '{value}' is outside 2..7680 pixels.")
    if width % 2 or height % 2:
        raise BridgeError(
            f"Resolution '{value}' has an odd dimension.",
            "H.264/H.265 need even width and height; use 1920x1080, not 1921x1080.",
        )
    return width, height


def _time_value(value: str) -> float:
    text = str(value)
    if text.endswith("%"):
        return 0.0
    parts = text.split(":")
    try:
        numbers = [float(part) for part in parts]
    except ValueError:
        return 0.0
    seconds = 0.0
    for number in numbers:
        seconds = seconds * 60 + number
    return seconds


def _int_or_none(value: Any) -> int | None:
    try:
        return int(value)
    except (TypeError, ValueError):
        return None


def _timeout(arguments: dict, default: float) -> float:
    value = arguments.get("timeout_seconds")
    if value is None:
        return default
    seconds = float(value)
    return max(5.0, min(MAXIMUM_TIMEOUT, seconds))


# ---- MCP stdio loop -----------------------------------------------------


def write_message(message: dict) -> None:
    sys.stdout.write(json.dumps(message, separators=(",", ":"), ensure_ascii=False) + "\n")
    sys.stdout.flush()


def result_response(message_id, result: dict) -> dict:
    return {"jsonrpc": "2.0", "id": message_id, "result": result}


def error_response(message_id, code: int, text: str) -> dict:
    return {"jsonrpc": "2.0", "id": message_id, "error": {"code": code, "message": text}}


def tool_result(value: dict | None, text: str, is_error: bool = False) -> dict:
    result: dict = {"content": [{"type": "text", "text": text}], "isError": is_error}
    if value is not None:
        result["structuredContent"] = value
    return result


def main() -> int:
    parser = argparse.ArgumentParser(description="Aworkit FFmpeg bridge (MCP over stdio)")
    parser.add_argument("--ffmpeg", default=os.environ.get("FFMPEG_PATH", "ffmpeg"))
    parser.add_argument("--ffprobe", default=os.environ.get("FFPROBE_PATH", "ffprobe"))
    parser.add_argument("--workdir", default=os.environ.get("FFMPEG_BRIDGE_WORKDIR", os.getcwd()))
    parser.add_argument("--timeout", type=float, default=DEFAULT_TIMEOUT)
    parser.add_argument("--selftest", action="store_true", help="Print one JSON doctor result and exit.")
    args = parser.parse_args()

    bridge = Bridge(
        ffmpeg=args.ffmpeg,
        ffprobe=args.ffprobe,
        workdir=os.path.abspath(os.path.expanduser(args.workdir)),
        timeout=max(5.0, min(MAXIMUM_TIMEOUT, args.timeout)),
    )

    if args.selftest:
        try:
            json.dump(bridge.doctor(), sys.stdout, indent=2, sort_keys=True)
            sys.stdout.write("\n")
            return 0
        except BridgeError as error:
            sys.stderr.write(f"ffmpeg-bridge selftest: {error} {error.fix or ''}\n")
            return 1

    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            message = json.loads(line)
        except json.JSONDecodeError:
            sys.stderr.write("ffmpeg-bridge: ignored a malformed JSON-RPC line\n")
            continue
        method = message.get("method")
        message_id = message.get("id")
        if method is None or message_id is None:
            continue  # response, or a notification such as notifications/initialized
        if method == "initialize":
            write_message(
                result_response(
                    message_id,
                    {
                        "protocolVersion": PROTOCOL_VERSION,
                        "capabilities": {"tools": {"listChanged": False}},
                        "serverInfo": {"name": SERVER_NAME, "version": SERVER_VERSION},
                    },
                )
            )
        elif method in ("ping", "logging/setLevel"):
            write_message(result_response(message_id, {}))
        elif method == "tools/list":
            write_message(result_response(message_id, {"tools": tool_definitions()}))
        elif method == "tools/call":
            params = message.get("params") or {}
            name = params.get("name")
            arguments = params.get("arguments") or {}
            try:
                value = bridge.call(name, arguments if isinstance(arguments, dict) else {})
                write_message(
                    result_response(
                        message_id,
                        tool_result(value, _text(value)),
                    )
                )
            except BridgeError as error:
                text = str(error) + (f"\nFix: {error.fix}" if error.fix else "")
                write_message(result_response(message_id, tool_result(None, text, is_error=True)))
            except Exception as error:  # never expose a traceback to the model
                sys.stderr.write(f"ffmpeg-bridge: tool '{name}' failed: {error}\n")
                write_message(
                    result_response(
                        message_id,
                        tool_result(None, f"The FFmpeg tool call failed: {error}", is_error=True),
                    )
                )
        else:
            # An unknown method is the documented signal that this server is
            # legacy, so a modern client retries with `initialize`.
            write_message(error_response(message_id, -32601, f"Method not found: {method}"))
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except BrokenPipeError:
        raise SystemExit(0)
