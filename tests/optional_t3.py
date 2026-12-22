import json
import os
import subprocess
import tempfile
from pathlib import Path

from desktop import exchange, get, read_prompt
from mesh import Machine, stop, until

BIN = Path(os.environ.get("TETRA_BIN", "target/debug/tetra-mesh")).resolve()


def verify(a, b):
    def run(peer, *args, key=""):
        return subprocess.run([BIN, *args], env=peer.env, input=key, text=True,
                              capture_output=True, timeout=20, check=True).stdout

    def enroll(peer, key=""):
        result = run(peer, "join" if key else "init", "--name", peer.name,
                     "--no-service", "--local-port", str(peer.port), key=key)
        peer.daemon = subprocess.Popen([BIN, "run"], env=peer.env)
        return result

    prompts = b.base / "prompts"
    for name, action in [("osascript", "cat"), ("xdg-open", 'echo "$1"')]:
        opener = b.base / name
        opener.write_text(f'#!/bin/sh\n{action} >> "$TEST_PROMPTS"\n')
        opener.chmod(0o700)
    b.env.update(PATH=str(b.base) + os.pathsep + b.env["PATH"], TEST_PROMPTS=str(prompts))
    conflict = subprocess.run([BIN, "join", "--full-access", "--access", "read-only"],
                              env=b.env, input="", text=True, capture_output=True)
    assert conflict.returncode == 2 and "--full-access" in conflict.stderr
    enroll(b, enroll(a))
    for peer in (a, b):
        status = json.loads(run(peer, "status", "--json"))
        assert not status["t3Enabled"] and status["access"] == "approval-required"
    until(lambda: a.peer("client").get("path") == "direct", "mesh offline")
    original = a.peer("client")["id"]
    a.start_server()
    b.start_server()
    run(a, "enable", "t3")
    run(b, "enable", "t3", "--allow", a.name)
    until(lambda: a.peer("client").get("link") == "linked", "one-way T3 failed")
    assert not b.links()
    assert a.links()[0]["access"] == "approval-required"
    assert a.peer("client")["id"] == original
    assert json.loads(run(a, "services", "--json"))[0]["allowed"] == []
    run(a, "allow", "t3", b.name)
    until(lambda: b.peer("owner").get("link") == "linked", "reverse grant failed")
    run(a, "deny", "t3", b.name)
    until(lambda: not b.links() and not a.sessions(), "T3 grant was not revoked")
    assert len(a.links()) == 1
    run(b, "desktop", "enable")
    run(a, "desktop", "allow", b.name)
    url, code = read_prompt(prompts, 1)
    assert get(url + "/api/auth/session", exchange(url, code))["authenticated"]
    assert not b.links()
    run(a, "disable", "t3")
    until(lambda: not b.peer(a.name).get("desktopUrl") and not a.sessions(), "desktop still active")
    until(lambda: not a.links() and not a.peer("client").get("url"), "T3 still active")
    assert a.peer("client")["path"] == "direct"
    print("Late T3 registration, independent grants, denial and disable passed")


with tempfile.TemporaryDirectory(dir="/tmp") as temp:
    peers = [Machine(Path(temp), name) for name in ("owner", "client")]
    try:
        verify(*peers)
    finally:
        for peer in peers:
            stop(peer.daemon)
            stop(peer.server)
