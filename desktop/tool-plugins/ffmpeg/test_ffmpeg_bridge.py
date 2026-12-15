#!/usr/bin/env python3
"""End-to-end check for the FFmpeg tool plugin.

Drives the bridge over real MCP stdio framing and runs a real FFmpeg: it
generates a small test clip, then probes, trims, converts, extracts audio, takes
a thumbnail, makes a GIF, uses the advanced escape hatch, and checks the error
and degraded paths. Skips cleanly when FFmpeg is not installed.

    python3 test_ffmpeg_bridge.py
"""

from __future__ import annotations

import hashlib
import importlib.util
import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
BRIDGE = HERE / "ffmpeg_bridge.py"


def call(bridge: subprocess.Popen, message: dict) -> dict:
    assert bridge.stdin is not None and bridge.stdout is not None
    bridge.stdin.write(json.dumps(message) + "\n")
    bridge.stdin.flush()
    line = bridge.stdout.readline()
    if not line:
        stderr = bridge.stderr.read() if bridge.stderr else ""
        raise AssertionError(f"bridge closed its output early\n{stderr}")
    return json.loads(line)


def start_bridge(
    workdir: Path,
    ffmpeg: str = "ffmpeg",
    ffprobe: str = "ffprobe",
    env: dict | None = None,
) -> subprocess.Popen:
    return subprocess.Popen(
        [
            sys.executable,
            str(BRIDGE),
            "--ffmpeg",
            ffmpeg,
            "--ffprobe",
            ffprobe,
            "--workdir",
            str(workdir),
        ],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env=env,
    )


def stop(bridge: subprocess.Popen) -> None:
    if bridge.poll() is None:
        bridge.stdin.close()
        bridge.terminate()
        try:
            bridge.wait(timeout=10)
        except subprocess.TimeoutExpired:
            bridge.kill()


def initialize(bridge: subprocess.Popen) -> None:
    reply = call(
        bridge,
        {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "ffmpeg-test", "version": "1"},
            },
        },
    )
    assert reply["result"]["protocolVersion"] == "2024-11-05", reply


def invoke(bridge: subprocess.Popen, request_id: int, name: str, arguments: dict) -> dict:
    reply = call(
        bridge,
        {
            "jsonrpc": "2.0",
            "id": request_id,
            "method": "tools/call",
            "params": {"name": name, "arguments": arguments},
        },
    )
    return reply["result"]


def generate_sample(path: Path) -> None:
    command = [
        "ffmpeg", "-y", "-nostdin", "-hide_banner", "-loglevel", "error",
        "-f", "lavfi", "-i", "testsrc=size=320x240:rate=10",
        "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000",
        "-t", "3", "-c:v", "libx264", "-pix_fmt", "yuv420p",
        "-c:a", "aac", "-shortest", str(path),
    ]
    subprocess.run(command, check=True, capture_output=True, text=True)


def generate_qc_sample(path: Path) -> None:
    """testsrc2 + sine with a black interval (2-3s) and a container metadata tag."""
    command = [
        "ffmpeg", "-y", "-nostdin", "-hide_banner", "-loglevel", "error",
        "-f", "lavfi", "-i", "testsrc2=size=320x240:rate=10:duration=6",
        "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:duration=6",
        "-vf", "drawbox=enable='between(t,2,3)':color=black:t=fill",
        "-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac",
        "-metadata", "leak_tag=SECRET_LEAK_VALUE",
        "-movflags", "+use_metadata_tags",
        "-shortest", str(path),
    ]
    subprocess.run(command, check=True, capture_output=True, text=True)


def generate_silent_sample(path: Path) -> None:
    """Small video-only clip used to check the no-audio QC path."""
    command = [
        "ffmpeg", "-y", "-nostdin", "-hide_banner", "-loglevel", "error",
        "-f", "lavfi", "-i", "testsrc2=size=160x120:rate=10:duration=2",
        "-c:v", "libx264", "-pix_fmt", "yuv420p", str(path),
    ]
    subprocess.run(command, check=True, capture_output=True, text=True)


def file_digest(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def assert_jpeg(path: Path) -> None:
    data = path.read_bytes()
    assert data[:3] == b"\xff\xd8\xff", (str(path), data[:8])
    assert len(data) > 100, (str(path), len(data))


def probe_size(path: Path) -> tuple[int, int]:
    output = subprocess.run(
        [
            "ffprobe", "-v", "error", "-select_streams", "v:0",
            "-show_entries", "stream=width,height", "-of", "csv=p=0", str(path),
        ],
        check=True,
        capture_output=True,
        text=True,
    ).stdout.strip()
    width, height = output.split(",")
    return int(width), int(height)


def load_bridge_module():
    spec = importlib.util.spec_from_file_location("ffmpeg_bridge", BRIDGE)
    module = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(module)
    return module


def check_resolution_and_paths() -> None:
    """Executable resolution and path cleaning; runs without FFmpeg installed."""
    bridge = load_bridge_module()

    # Windows extended-length prefixes never leak into reported paths.
    assert bridge._clean_path("\\\\?\\C:\\media\\in.mp4") == "C:\\media\\in.mp4"
    assert bridge._clean_path("\\\\?\\UNC\\server\\share\\clip.mp4") == "\\\\server\\share\\clip.mp4"
    assert bridge._clean_path("/plain/posix/path.mp4") == "/plain/posix/path.mp4"

    no_which = lambda name: None  # noqa: E731
    # An explicit path is used exactly as given and attributed to the argument.
    found, source = bridge.resolve_executable(
        str(BRIDGE), env_name="FFMPEG_PATH", default_name="ffmpeg", environ={}, which=no_which
    )
    assert found == bridge._clean_path(str(BRIDGE)), (found, source)
    assert source == "argument", source

    # An explicit path that does not exist fails loudly instead of guessing.
    found, source = bridge.resolve_executable(
        "/nonexistent/ffmpeg", env_name="FFMPEG_PATH", default_name="ffmpeg",
        environ={}, which=no_which,
    )
    assert found is None and source == "argument", (found, source)

    # The environment override wins over a bare default command name.
    found, source = bridge.resolve_executable(
        "ffmpeg", env_name="FFMPEG_PATH", default_name="ffmpeg",
        environ={"FFMPEG_PATH": str(BRIDGE)}, which=no_which,
    )
    assert found == bridge._clean_path(str(BRIDGE)), (found, source)
    assert source == "environment FFMPEG_PATH", source

    # A well-known folder is found even when nothing is on PATH.
    with tempfile.TemporaryDirectory(prefix="aworkit-ffmpeg-resolve-") as folder:
        name = "aworkit-fake-ffmpeg"
        candidate = Path(folder) / (name + (".exe" if os.name == "nt" else ""))
        candidate.write_text("", encoding="utf-8")
        found, source = bridge.resolve_executable(
            name, env_name="FFMPEG_PATH", default_name=name,
            environ={}, which=no_which, extra_dirs=[folder],
        )
        assert found == str(candidate), (found, source)
        assert source.startswith("well-known folder"), source

    # Nothing found anywhere is reported as unresolved, never silently guessed.
    found, source = bridge.resolve_executable(
        "aworkit-no-such-executable", env_name="FFMPEG_PATH",
        default_name="aworkit-no-such-executable", environ={}, which=no_which,
    )
    assert found is None and source == "unresolved", (found, source)
    print("ffmpeg-bridge: resolution checks passed")


def check_plugin_catalog() -> None:
    """tool-plugin.json must parse and agree with the MCP server's tool list."""
    module = load_bridge_module()
    definitions = module.tool_definitions()
    manifest = json.loads((HERE / "tool-plugin.json").read_text(encoding="utf-8"))
    assert manifest["schemaVersion"] == 1, manifest
    server = {tool["name"]: tool for tool in definitions}
    seed = {tool["name"]: tool for tool in manifest["tools"]}
    assert list(seed) == list(server), (list(seed), list(server))
    for name, definition in server.items():
        entry = seed[name]
        assert entry["enabled"] is True, name
        assert entry["inputSchema"]["type"] == "object", name
        assert entry["inputSchema"].get("additionalProperties") is False, name
        assert set(entry["inputSchema"]["properties"]) == set(definition["inputSchema"]["properties"]), name
        assert entry["inputSchema"].get("required", []) == definition["inputSchema"].get("required", []), name
        assert entry["annotations"] == definition["annotations"], name
    for name in ("ffmpeg_sample_frames", "ffmpeg_qc_probe"):
        assert seed[name]["inputSchema"] == server[name]["inputSchema"], name
        assert seed[name]["description"] == server[name]["description"], name
    print("ffmpeg-bridge: plugin catalog checks passed")


def main() -> int:
    check_resolution_and_paths()
    check_plugin_catalog()
    if shutil.which("ffmpeg") is None or shutil.which("ffprobe") is None:
        print("ffmpeg-bridge: skipped (ffmpeg/ffprobe not on PATH)")
        return 0
    encoders = subprocess.run(
        ["ffmpeg", "-hide_banner", "-encoders"], capture_output=True, text=True
    ).stdout
    if " libx264 " not in encoders or " aac " not in encoders:
        print("ffmpeg-bridge: skipped (this build lacks libx264 or aac)")
        return 0

    with tempfile.TemporaryDirectory(prefix="aworkit-ffmpeg-") as folder:
        workdir = Path(folder)
        sample = workdir / "sample.mp4"
        generate_sample(sample)
        qc_sample = workdir / "qc_sample.mp4"
        generate_qc_sample(qc_sample)
        silent_sample = workdir / "silent.mp4"
        generate_silent_sample(silent_sample)

        bridge = start_bridge(workdir)
        try:
            initialize(bridge)

            catalog = call(
                bridge,
                {"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}},
            )["result"]["tools"]
            names = [tool["name"] for tool in catalog]
            assert names == [
                "ffmpeg_doctor",
                "ffmpeg_probe",
                "ffmpeg_sample_frames",
                "ffmpeg_qc_probe",
                "ffmpeg_convert",
                "ffmpeg_trim",
                "ffmpeg_extract_audio",
                "ffmpeg_thumbnail",
                "ffmpeg_gif",
                "ffmpeg_run",
            ], names
            catalog_map = {tool["name"]: tool for tool in catalog}
            assert catalog_map["ffmpeg_qc_probe"]["annotations"] == {
                "readOnlyHint": True, "destructiveHint": False,
            }, catalog_map["ffmpeg_qc_probe"]
            assert catalog_map["ffmpeg_sample_frames"]["annotations"] == {
                "readOnlyHint": False, "destructiveHint": False,
            }, catalog_map["ffmpeg_sample_frames"]

            doctor = invoke(bridge, 3, "ffmpeg_doctor", {})
            assert doctor["isError"] is False, doctor
            assert "libx264" in doctor["structuredContent"]["encoders_available"], doctor
            # Resolved executable paths are ordinary OS paths, never `\\?\...`.
            assert not doctor["structuredContent"]["ffmpeg_path"].startswith("\\\\?\\"), doctor
            assert not doctor["structuredContent"]["ffprobe_path"].startswith("\\\\?\\"), doctor

            probe = invoke(bridge, 4, "ffmpeg_probe", {"input": "sample.mp4"})
            media = probe["structuredContent"]["media"]
            assert 2.5 <= float(media["duration"]) <= 3.5, media
            video = next(s for s in media["streams"] if s["type"] == "video")
            audio = next(s for s in media["streams"] if s["type"] == "audio")
            assert video["size"] == "320x240", video
            assert audio["sample_rate"] == "48000", audio

            trimmed = invoke(
                bridge, 5, "ffmpeg_trim",
                {"input": "sample.mp4", "output": "trimmed.mp4", "start": "0", "duration": "1.5", "mode": "copy"},
            )
            assert trimmed["isError"] is False, trimmed
            assert Path(trimmed["structuredContent"]["output"]).is_file(), trimmed

            encoded = invoke(
                bridge, 6, "ffmpeg_trim",
                {"input": "sample.mp4", "output": "encoded.mp4", "start": "00:00:01", "duration": "1", "mode": "encode"},
            )
            assert encoded["isError"] is False, encoded

            converted = invoke(
                bridge, 7, "ffmpeg_convert",
                {"input": "sample.mp4", "output": "small.mp4", "video_codec": "libx264",
                 "crf": 30, "preset": "veryfast", "resolution": "160x120", "fit": "pad",
                 "audio_codec": "aac", "audio_bitrate": "96k"},
            )
            assert converted["isError"] is False, converted
            out_video = next(
                s for s in converted["structuredContent"]["validation"]["streams"] if s["type"] == "video"
            )
            assert out_video["size"] == "160x120", converted

            audio = invoke(
                bridge, 8, "ffmpeg_extract_audio",
                {"input": "sample.mp4", "output": "voice.wav", "format": "wav", "channels": 1, "normalize": True},
            )
            assert audio["isError"] is False, audio
            wav = next(
                s for s in audio["structuredContent"]["validation"]["streams"] if s["type"] == "audio"
            )
            assert wav["channels"] == 1, audio

            thumb = invoke(
                bridge, 9, "ffmpeg_thumbnail",
                {"input": "sample.mp4", "output": "cover.jpg", "timestamp": "00:00:01", "width": 160},
            )
            assert thumb["isError"] is False, thumb
            assert Path(thumb["structuredContent"]["output"]).is_file(), thumb

            gif = invoke(
                bridge, 10, "ffmpeg_gif",
                {"input": "sample.mp4", "output": "loop.gif", "start": "0", "duration": "1", "fps": 8, "width": 160},
            )
            assert gif["isError"] is False, gif
            assert Path(gif["structuredContent"]["output"]).stat().st_size > 0, gif

            advanced = invoke(
                bridge, 11, "ffmpeg_run",
                {"args": ["-i", "sample.mp4", "-vf", "hflip", "-c:a", "copy", "flipped.mp4"]},
            )
            assert advanced["isError"] is False, advanced
            assert (workdir / "flipped.mp4").is_file(), advanced

            # The input is protected: an output that equals the input is refused.
            refused = invoke(
                bridge, 12, "ffmpeg_convert",
                {"input": "sample.mp4", "output": "sample.mp4", "video_codec": "libx264"},
            )
            assert refused["isError"] is True, refused
            assert "overwrite the input" in refused["content"][0]["text"].lower(), refused

            missing = invoke(bridge, 13, "ffmpeg_probe", {"input": "does-not-exist.mp4"})
            assert missing["isError"] is True, missing
            assert "not found" in missing["content"][0]["text"].lower(), missing

            # An existing output is not replaced without overwrite.
            again = invoke(
                bridge, 14, "ffmpeg_trim",
                {"input": "sample.mp4", "output": "trimmed.mp4", "start": "0", "duration": "1", "mode": "copy"},
            )
            assert again["isError"] is True, again
            assert "already exists" in again["content"][0]["text"].lower(), again

            # `end` becomes a bounded duration; encode mode proves the precision.
            ranged = invoke(
                bridge, 15, "ffmpeg_trim",
                {"input": "sample.mp4", "output": "ranged.mp4", "start": "00:00:01", "end": "00:00:02", "mode": "encode"},
            )
            assert ranged["isError"] is False, ranged
            ranged_duration = float(ranged["structuredContent"]["validation"]["duration"])
            assert 0.6 <= ranged_duration <= 1.4, ranged

            # ---- ffmpeg_qc_probe and ffmpeg_sample_frames ---------------
            qc_digest_before = file_digest(qc_sample)

            qc = invoke(bridge, 16, "ffmpeg_qc_probe", {"input_path": "qc_sample.mp4"})
            assert qc["isError"] is False, qc
            qc_data = qc["structuredContent"]
            assert set(qc_data) == {"passed", "video", "audio", "anomalies", "failures"}, qc_data
            assert qc_data["passed"] is True, qc_data
            assert qc_data["failures"] == [], qc_data
            assert qc_data["video"]["width"] == 320, qc_data
            assert qc_data["video"]["height"] == 240, qc_data
            assert qc_data["video"]["codec"] == "h264", qc_data
            assert qc_data["video"]["pixFmt"] == "yuv420p", qc_data
            assert abs(qc_data["video"]["fps"] - 10.0) < 0.01, qc_data
            assert 5.0 <= qc_data["video"]["durationSec"] <= 7.0, qc_data
            assert qc_data["audio"]["codec"] == "aac", qc_data
            assert qc_data["audio"]["sampleRate"] == 48000, qc_data
            assert qc_data["audio"]["channels"] >= 1, qc_data
            assert qc_data["audio"]["integratedLufs"] is not None, qc_data
            assert qc_data["audio"]["truePeakDbtp"] is not None, qc_data
            assert qc_data["anomalies"]["blackIntervals"], qc_data
            first_black = qc_data["anomalies"]["blackIntervals"][0]
            assert set(first_black) == {"startSec", "endSec", "durationSec"}, first_black
            assert 1.5 <= first_black["startSec"] <= 2.5, first_black
            assert 2.5 <= first_black["endSec"] <= 3.5, first_black
            assert qc_data["anomalies"]["metadataLeaks"] == [], qc_data
            assert isinstance(qc_data["anomalies"]["freezeIntervals"], list), qc_data

            failing_args = {
                "input_path": "qc_sample.mp4",
                "expected_width": 1920,
                "expected_height": 1080,
                "expected_fps": 30,
                "target_lufs": -14.0,
                "lufs_tolerance": 1.0,
                "max_true_peak_dbtp": -100.0,
                "black_min_duration": 0.5,
                "freeze_min_duration": 0.5,
                "forbid_metadata_patterns": ["SECRET_LEAK", "handler_name"],
            }
            failed_qc = invoke(bridge, 17, "ffmpeg_qc_probe", failing_args)
            assert failed_qc["isError"] is False, failed_qc
            failed = failed_qc["structuredContent"]
            assert failed["passed"] is False, failed
            failures_text = "\n".join(failed["failures"]).lower()
            for needle in (
                "width", "height", "fps", "integrated loudness",
                "true peak", "black interval", "freeze interval", "metadata leak",
            ):
                assert needle in failures_text, failed["failures"]
            leaks = failed["anomalies"]["metadataLeaks"]
            assert any(
                leak["source"] == "container"
                and leak["key"].lower() == "leak_tag"
                and leak["value"] == "SECRET_LEAK_VALUE"
                and leak["pattern"] == "SECRET_LEAK"
                for leak in leaks
            ), leaks
            assert any(
                leak["source"].startswith("stream:")
                and leak["key"] == "handler_name"
                and leak["pattern"] == "handler_name"
                for leak in leaks
            ), leaks
            # Deterministic output: the same call returns byte-identical JSON data.
            repeat_qc = invoke(bridge, 18, "ffmpeg_qc_probe", failing_args)
            assert repeat_qc["structuredContent"] == failed, (repeat_qc, failed)

            passing_qc = invoke(
                bridge, 19, "ffmpeg_qc_probe",
                {
                    "input_path": "qc_sample.mp4",
                    "expected_width": 320,
                    "expected_height": 240,
                    "expected_fps": 10,
                    "target_lufs": qc_data["audio"]["integratedLufs"] + 0.5,
                    "lufs_tolerance": 1.0,
                    "max_true_peak_dbtp": qc_data["audio"]["truePeakDbtp"] + 0.5,
                },
            )
            assert passing_qc["isError"] is False, passing_qc
            assert passing_qc["structuredContent"]["passed"] is True, passing_qc
            assert passing_qc["structuredContent"]["failures"] == [], passing_qc

            bad_fps = invoke(
                bridge, 20, "ffmpeg_qc_probe",
                {"input_path": "qc_sample.mp4", "expected_fps": 0},
            )
            assert bad_fps["isError"] is True, bad_fps
            bad_patterns = invoke(
                bridge, 21, "ffmpeg_qc_probe",
                {"input_path": "qc_sample.mp4", "forbid_metadata_patterns": "SECRET"},
            )
            assert bad_patterns["isError"] is True, bad_patterns
            missing_qc = invoke(bridge, 22, "ffmpeg_qc_probe", {"input_path": "missing.mp4"})
            assert missing_qc["isError"] is True, missing_qc

            # A video without audio reports null audio fields instead of failing.
            silent_qc = invoke(bridge, 34, "ffmpeg_qc_probe", {"input_path": "silent.mp4"})
            assert silent_qc["isError"] is False, silent_qc
            silent_data = silent_qc["structuredContent"]
            assert silent_data["passed"] is True, silent_data
            assert silent_data["video"]["width"] == 160, silent_data
            assert silent_data["video"]["height"] == 120, silent_data
            assert silent_data["audio"] == {
                "codec": None,
                "sampleRate": None,
                "channels": None,
                "integratedLufs": None,
                "truePeakDbtp": None,
            }, silent_data

            sampled = invoke(
                bridge, 23, "ffmpeg_sample_frames",
                {
                    "input_path": "qc_sample.mp4",
                    "output_dir": "frames_a",
                    "count": 4,
                    "timestamps": [0.5, 1.2, 0.5, 99],
                    "max_width": 200,
                    "safe_zone_overlay": "none",
                },
            )
            assert sampled["isError"] is False, sampled
            sampled_data = sampled["structuredContent"]
            assert set(sampled_data) == {
                "frames", "contactSheetPath", "width", "height", "durationSec",
            }, sampled_data
            assert sampled_data["width"] == 320, sampled_data
            assert sampled_data["height"] == 240, sampled_data
            duration_sec = sampled_data["durationSec"]
            assert 5.0 <= duration_sec <= 7.0, sampled_data
            frames = sampled_data["frames"]
            timestamps = [frame["timestampSec"] for frame in frames]
            assert timestamps == sorted(timestamps), timestamps
            assert len(set(timestamps)) == len(timestamps), timestamps
            assert len(timestamps) >= 6, timestamps  # 4 evenly spaced + 0.5 + 1.2 + clamped 99
            for requested in (0.5, 1.2):
                assert any(abs(value - requested) < 0.002 for value in timestamps), timestamps
            for index in range(4):
                expected = (index + 0.5) * duration_sec / 4
                assert any(abs(value - expected) < 0.02 for value in timestamps), (expected, timestamps)
            assert all(0.0 <= value < duration_sec for value in timestamps), timestamps
            input_resolved = qc_sample.resolve()
            for frame in frames:
                frame_path = Path(frame["path"])
                assert frame_path.is_file(), frame
                assert frame_path.resolve() != input_resolved, frame
                assert_jpeg(frame_path)
                frame_width, frame_height = probe_size(frame_path)
                assert frame_width == 200 and frame_height > 0 and frame_height % 2 == 0, (
                    frame_width, frame_height,
                )
            contact_sheet = Path(sampled_data["contactSheetPath"])
            assert contact_sheet.is_file() and contact_sheet.name == "contact_sheet.jpg", sampled_data
            assert contact_sheet.resolve() != input_resolved, sampled_data
            assert_jpeg(contact_sheet)
            sheet_width, sheet_height = probe_size(contact_sheet)
            assert sheet_width > 200 and sheet_height > 0, (sheet_width, sheet_height)

            # Safe-zone overlay changes the contact sheet only, never individual frames.
            overlaid = invoke(
                bridge, 24, "ffmpeg_sample_frames",
                {
                    "input_path": "qc_sample.mp4",
                    "output_dir": "frames_b",
                    "count": 4,
                    "timestamps": [0.5, 1.2, 0.5, 99],
                    "max_width": 200,
                    "safe_zone_overlay": "tiktok_9x16",
                },
            )
            assert overlaid["isError"] is False, overlaid
            overlaid_data = overlaid["structuredContent"]
            overlaid_frames = overlaid_data["frames"]
            assert [f["timestampSec"] for f in overlaid_frames] == timestamps, overlaid_frames
            overlaid_sheet = Path(overlaid_data["contactSheetPath"])
            assert overlaid_sheet.is_file(), overlaid_data
            assert_jpeg(overlaid_sheet)
            assert file_digest(overlaid_sheet) != file_digest(contact_sheet), "safe-zone overlay did not alter the sheet"
            assert file_digest(Path(overlaid_frames[0]["path"])) == file_digest(Path(frames[0]["path"])), (
                "safe-zone overlay must not change individual frames"
            )

            # contact_sheet false still extracts frames and omits the sheet.
            no_sheet = invoke(
                bridge, 25, "ffmpeg_sample_frames",
                {
                    "input_path": "qc_sample.mp4",
                    "output_dir": "frames_c",
                    "count": 5,
                    "contact_sheet": False,
                    "max_width": 160,
                },
            )
            assert no_sheet["isError"] is False, no_sheet
            no_sheet_data = no_sheet["structuredContent"]
            assert no_sheet_data["contactSheetPath"] is None, no_sheet_data
            assert len(no_sheet_data["frames"]) == 5, no_sheet_data
            assert not (workdir / "frames_c" / "contact_sheet.jpg").exists(), no_sheet_data

            # A grid that does not fill its last row still renders a valid contact sheet.
            partial = invoke(
                bridge, 26, "ffmpeg_sample_frames",
                {
                    "input_path": "qc_sample.mp4",
                    "output_dir": "frames_d",
                    "count": 5,
                    "max_width": 160,
                    "safe_zone_overlay": "reels_9x16",
                },
            )
            assert partial["isError"] is False, partial
            partial_sheet = Path(partial["structuredContent"]["contactSheetPath"])
            assert partial_sheet.is_file(), partial
            assert_jpeg(partial_sheet)
            partial_width, partial_height = probe_size(partial_sheet)
            assert partial_width > 160 and partial_height > 0, (partial_width, partial_height)

            validation_cases = [
                (27, {"input_path": "qc_sample.mp4", "output_dir": "bad_1", "count": 0}, "at least 1"),
                (28, {"input_path": "qc_sample.mp4", "output_dir": "bad_2", "count": 17}, "at most 16"),
                (29, {"input_path": "qc_sample.mp4", "output_dir": "bad_3", "safe_zone_overlay": "youtube"}, "unsupported"),
                (30, {"input_path": "qc_sample.mp4", "output_dir": "bad_4", "timestamps": "nope"}, "list"),
                (31, {"input_path": "qc_sample.mp4", "output_dir": "sample.mp4"}, "not a folder"),
                (32, {"input_path": "missing.mp4", "output_dir": "bad_6"}, "not found"),
                (33, {"input_path": "qc_sample.mp4", "output_dir": "bad_7", "max_width": 4}, "at least 16"),
                (35, {"input_path": "qc_sample.mp4", "output_dir": "bad_8", "extra": True}, "unsupported argument"),
            ]
            for request_id, arguments, needle in validation_cases:
                reply = invoke(bridge, request_id, "ffmpeg_sample_frames", arguments)
                assert reply["isError"] is True, (arguments, reply)
                assert needle in reply["content"][0]["text"].lower(), (arguments, reply)

            # Neither new tool may modify or overwrite the input video.
            assert file_digest(qc_sample) == qc_digest_before, "qc_sample.mp4 was modified"
        finally:
            stop(bridge)

        # Degraded path: a missing ffmpeg is a named error, never a crash.
        offline = start_bridge(workdir, ffmpeg="/nonexistent/ffmpeg", ffprobe="/nonexistent/ffprobe")
        try:
            initialize(offline)
            broken = invoke(offline, 1, "ffmpeg_doctor", {})
            assert broken["isError"] is True, broken
            text = broken["content"][0]["text"]
            assert "not found" in text.lower(), broken
            assert "--ffmpeg" in text, broken
        finally:
            stop(offline)

        # FFMPEG_PATH locates FFmpeg even when the command name is wrong.
        located = start_bridge(
            workdir,
            ffmpeg="not-a-real-ffmpeg-name",
            ffprobe="not-a-real-ffprobe-name",
            env={**os.environ, "FFMPEG_PATH": shutil.which("ffmpeg"),
                 "FFPROBE_PATH": shutil.which("ffprobe")},
        )
        try:
            initialize(located)
            found = invoke(located, 1, "ffmpeg_doctor", {})
            assert found["isError"] is False, found
            content = found["structuredContent"]
            assert content["ffmpeg_source"] == "environment FFMPEG_PATH", content
            assert content["ffprobe_source"] == "environment FFPROBE_PATH", content
            assert "not-a-real-ffmpeg-name" not in content["ffmpeg_path"], content
        finally:
            stop(located)

        print("ffmpeg-bridge: all checks passed")
        return 0


if __name__ == "__main__":
    raise SystemExit(main())
