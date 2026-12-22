import json
import os
import platform
import shutil
import socket
import subprocess
import sys
import tempfile
from pathlib import Path

from mesh import available_port, stop, until

source = Path(sys.argv[1]).resolve()
system = "macos" if sys.platform == "darwin" else "linux"
arch = "arm64" if platform.machine() in ("arm64", "aarch64") else "x86_64"
asset = f"tetra-mesh-{system}-{arch}"
version = json.loads((source / "manifest.json").read_text())["version"]
binary = Path(os.environ.get("TETRA_BIN", "target/debug/tetra-mesh")).resolve()


def check(root):
    release = root / "release"
    release.mkdir()
    for name in ("manifest.json", "manifest.sig", asset):
        shutil.copy2(source / name, release / name)
    exe = root / "tetra-mesh"
    compat = root / "t3-mesh"
    shutil.copy2(binary, exe)
    shutil.copy2(binary, compat)
    home = root / "mesh"
    env = dict(os.environ, HOME=str(root), TETRA_MESH_HOME=str(home),
               PATH=str(root) + os.pathsep + os.environ["PATH"])

    def run(*args, ok=True):
        result = subprocess.run([exe, *args], env=env, capture_output=True, text=True, timeout=35)
        assert (result.returncode == 0) == ok, result.stderr
        return result.stdout if ok else result.stderr

    args = ("update", "--from", str(release))
    assert "up to date" in run(*args, "--check")
    for name in ("manifest.json", "manifest.sig", asset):
        with (release / name).open("r+b") as stream:
            stream.write(b"X" if stream.read(1) != b"X" else b"Y")
        run(*args, "--force", ok=False)
        assert exe.read_bytes() == compat.read_bytes() == binary.read_bytes()
        shutil.copy2(source / name, release / name)
    run("init", "--name", "test", "--local-port", str(available_port(socket.SOCK_DGRAM)), "--no-service")
    state = (home / "state.json").read_bytes()
    for manager in ("launchctl", "systemctl"):
        fake = root / manager
        fake.write_text('''#!/bin/sh
case "$*" in
    "print "*) echo "pid = $TEST_PID" ;;
    *" show "*) echo "$TEST_PID" ;;
    *kickstart*|*" restart "*)
        if test -f "$HOME/failed"; then exit 0; fi
        touch "$HOME/failed"
        exit 1 ;;
esac
''')
        fake.chmod(0o700)
    daemon = subprocess.Popen([exe, "run"], env=env)
    env["TEST_PID"] = str(daemon.pid)
    try:
        until(lambda: (home / "mesh.sock").exists(), "test daemon offline")
        previous = (exe.stat().st_ino, compat.stat().st_ino)
        error = run(*args, "--force", ok=False)
        assert "previous installation restored" in error, error
        assert previous == (exe.stat().st_ino, compat.stat().st_ino)
        assert (home / "state.json").read_bytes() == state
        assert (root / "failed").exists()
    finally:
        stop(daemon)
    run(*args, "--force")
    assert exe.read_bytes() == compat.read_bytes() == (release / asset).read_bytes()
    assert version in run("--version")
    assert (home / "state.json").read_bytes() == state
    assert not list(root.glob(".tetra-update-*"))
    print("Signature, checksum, failed restart rollback, successful replacement and state preservation passed")


with tempfile.TemporaryDirectory(dir="/tmp") as tmp:
    check(Path(tmp))
