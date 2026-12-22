"""Exercise setup with disposable profiles and fake OS service managers."""

import os
import plistlib
import subprocess
import sys
import tempfile
from pathlib import Path

TETRA = Path(os.environ.get("TETRA_BIN", "target/debug/tetra-mesh")).resolve()


def check(root, binary):
    home = root / "mesh profile"
    data = root / "userdata"
    data.mkdir()
    (data / "environment-id").write_text("00000000-1111-2222-3333-444444444444")
    (data / "server-runtime.json").write_text('{"port":3773}')
    env = dict(os.environ, HOME=str(root), T3CODE_HOME=str(root), TETRA_MESH_HOME=str(home),
               XDG_CONFIG_HOME=str(root / ".config"), PATH=str(root))

    def fake(cmd, body):
        path = root / cmd
        path.write_text('#!/bin/sh\necho "' + cmd + ' $*" >> "$HOME/calls"\n' + body)
        path.chmod(0o700)

    fake("t3", "exit 1")
    fake("launchctl", """
case "$1" in
    print)
        if test -f "$HOME/unloading"; then
            /bin/rm "$HOME/unloading"
            echo "state = terminating"
            exit 0
        fi
        test -f "$HOME/loaded" || exit 1
        echo "state = running";;
    bootstrap) : > "$HOME/loaded";;
    bootout) /bin/mv "$HOME/loaded" "$HOME/unloading";;
esac
""")
    fake("loginctl", """
case "$1" in
    show-user) if test -f "$HOME/linger"; then echo yes; else echo no; fi;;
    enable-linger) test -z "$DENY" || exit 1; : > "$HOME/linger";;
esac
""")
    fake("systemctl", """
case "$2" in
    is-active) test "$3" = --quiet || echo active;;
    is-enabled) test "$3" = --quiet || echo enabled;;
esac
""")

    def run(*args, fail=False):
        p = subprocess.run([binary, *args], env=env, capture_output=True, text=True, timeout=15)
        assert (p.returncode != 0) == fail, (args, p.stderr)
        return p.stderr if fail else p.stdout.strip()

    run("up", fail=True)
    key = run("init", "--name", "test")
    assert key.startswith("t3m_") and len(key.splitlines()) == 1
    state = (home / "state.json").read_bytes()
    calls = root / "calls"
    name = "tetra-mesh"
    if sys.platform == "darwin":
        unit = root / f"Library/LaunchAgents/dev.{name}.agent.plist"
        plist = plistlib.loads(unit.read_bytes())
        assert plist["RunAtLoad"] and plist["KeepAlive"]
        assert plist["ProgramArguments"] == [str(binary), "--home", str(home), "run"]
        assert "launchctl enable " in calls.read_text()
        assert "Start at login: enabled" in run("service", "status")
        plist["ProgramArguments"][0] = str(root / "t3-mesh")
        unit.write_bytes(plistlib.dumps(plist))
        run("up")
        assert plistlib.loads(unit.read_bytes())["ProgramArguments"][0] == str(binary)
    else:
        unit = root / f".config/systemd/user/{name}.service"
        assert "Restart=always" in unit.read_text()
        assert "WantedBy=default.target" in unit.read_text()
        assert "loginctl enable-linger --no-ask-password" in calls.read_text()
        assert f"systemctl --user enable {name}.service" in calls.read_text()
        assert "Lingering: enabled" in run("service", "status")

    calls.write_text("")
    run("up")
    assert "enable-linger" not in calls.read_text()
    assert "bootout" not in calls.read_text() and "restart" not in calls.read_text()
    run("service", "uninstall")
    assert not unit.exists()
    if sys.platform == "linux":
        (root / "linger").unlink()
        env["DENY"] = "1"
        assert "sudo loginctl enable-linger" in run("up", fail=True)
        assert not unit.exists()
        del env["DENY"]
    run("up")
    assert unit.exists() and (home / "state.json").read_bytes() == state

    assert len(list(unit.parent.iterdir())) == 1


with tempfile.TemporaryDirectory() as directory:
    check(Path(directory).resolve(), TETRA)
print("Automatic installation, startup, repair and identity preservation passed")
