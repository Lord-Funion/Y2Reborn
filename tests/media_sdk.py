#!/usr/bin/env python3
"""Exercise the local media SDK through a running headless Reborn."""

import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import time


def call(path, op, *, raw=None, payload=b"", version=1, **fields):
    with socket.socket(socket.AF_UNIX) as connection:
        connection.settimeout(10)
        connection.connect(str(path))
        header = json.dumps({"version": version, "command": {"op": op, **fields}}).encode()
        connection.sendall((raw if raw is not None else header) + b"\n" + payload)
        connection.shutdown(socket.SHUT_WR)
        with connection.makefile("rb") as response:
            result = json.loads(response.readline(1024))
        assert result["version"] == 1, result
        return result["result"]


def check(path, op, expected, **fields):
    result = call(path, op, **fields)
    assert result == expected, (op, result, expected)


def denied(path, op, code, **fields):
    check(path, op, {"status": "error", "code": code}, **fields)


def ready(path, player, log, mode):
    for _ in range(150):
        if player.poll() is not None:
            raise AssertionError(log.read_text(errors="replace"))
        if path.is_socket() and path.stat().st_mode & 0o777 == mode:
            return
        time.sleep(0.1)
    raise AssertionError("Reborn did not open its socket")


def exercise(path, music, sample, example):
    payload = sample.read_bytes()
    imports = music / "Imports"
    imports.symlink_to(music.parent)
    denied(path, "import", "storage_unavailable", id="escape", bytes=len(payload))
    imports.unlink()
    check(path, "formats", {
        "status": "formats", "formats": ["mp4_h264_aac"], "max_bytes": 64 * 1024 * 1024,
    })
    denied(path, "formats", "unsupported_version", version=2)
    denied(path, "formats", "invalid_request", raw=b"{" + b" " * 1023)
    denied(path, "formats", "invalid_request", raw=b'{"version":1,"command":{"op":"formats","path":"/"}}')
    denied(path, "status", "invalid_id", id="../escape")
    denied(path, "import", "invalid_length", id="large", bytes=64 * 1024 * 1024 + 1)
    denied(path, "import", "incomplete", id="short", bytes=12, payload=b"short")
    denied(path, "import", "incomplete", id="extra", bytes=1, payload=b"extra")
    denied(path, "import", "unsupported_media", id="bad", bytes=12, payload=b"not an mp4!!")
    denied(path, "import", "unsupported_media", id="cut", bytes=len(payload)-1, payload=payload[:-1])
    assert list(imports.iterdir()) == [], list(imports.iterdir())
    target = imports / f"{os.geteuid()}-sample.mp4"
    target.symlink_to(sample)
    denied(path, "status", "storage_unavailable", id="sample")
    denied(path, "import", "exists", id="sample", bytes=len(payload))
    target.unlink()

    with socket.socket(socket.AF_UNIX) as unfinished:
        unfinished.connect(str(path))
        header = {"version": 1, "command": {"op": "import", "id": "stalled", "bytes": len(payload)}}
        unfinished.sendall(json.dumps(header).encode() + b"\n" + payload[:10])
        staged = imports / ".y2-media-sdk-upload"
        for _ in range(50):
            if staged.is_file():
                break
            time.sleep(0.02)
        assert staged.is_file() and not (imports / f"{os.geteuid()}-stalled.mp4").exists()
    check(path, "status", {"status": "import_status", "state": "missing"}, id="stalled")

    subprocess.run([str(example), str(sample), "sample"], check=True, timeout=75,
                   env=dict(os.environ, Y2_MEDIA_SOCKET=str(path)))
    assert target.read_bytes() == payload
    check(path, "status", {"status": "import_status", "state": "indexed"}, id="sample")
    denied(path, "rescan", "busy")
    denied(path, "import", "exists", id="sample", bytes=len(payload))
    assert target.read_bytes() == payload


def permissions(path, group):
    script = """
import json, socket, sys
with socket.socket(socket.AF_UNIX) as connection:
    try:
        connection.connect(sys.argv[1])
    except PermissionError:
        assert sys.argv[2] == "deny"
    else:
        assert sys.argv[2] == "allow"
        request = {"version": 1, "command": {"op": "status", "id": "sample"}}
        connection.sendall(json.dumps(request).encode() + b"\\n")
        with connection.makefile("rb") as response:
            assert json.loads(response.readline(1024))["result"] == {
                "status": "import_status", "state": "missing",
            }
"""
    for expected, groups in (("deny", []), ("allow", [group])):
        subprocess.run([sys.executable, "-c", script, str(path), expected],
                       user=65534, group=65534, extra_groups=groups, cwd="/tmp",
                       check=True, timeout=10)


def main(binary, sample, example):
    with tempfile.TemporaryDirectory(prefix="y2sdk-", dir="/tmp") as scratch:
        base = Path(scratch)
        state = base / "state"
        state.mkdir()
        settings = state / "media-sdk.json"
        group = 65431 if os.geteuid() == 0 else os.getegid()
        settings.write_text(json.dumps({"group": group}))
        settings.chmod(0o600)
        music = base / "music"
        public = base / "media-sdk/media.sock"
        stderr = base / "reborn.log"
        command = [str(binary), "--headless", "--data-dir", str(base), "--music-dir", str(music),
                   "--socket", str(base / "control.sock")]
        with stderr.open("w") as log, subprocess.Popen(command, stdout=log, stderr=log) as player:
            try:
                ready(public, player, stderr, 0o660)
                assert public.stat().st_mode & 0o777 == 0o660
                assert public.parent.stat().st_mode & 0o777 == 0o710
                exercise(public, music, sample, example)
                if os.geteuid() == 0:
                    # The headless socket lives in a private scratch directory by default.
                    base.chmod(0o711)
                    permissions(public, group)
            finally:
                player.terminate()
                player.wait(timeout=10)


if __name__ == "__main__":
    main(*(Path(arg).resolve(strict=True) for arg in sys.argv[1:]))
