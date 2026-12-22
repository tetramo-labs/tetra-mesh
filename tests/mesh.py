import json
import os
import socket
import subprocess
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

NETWORK = os.environ.get("MESH_NETWORK", "local")
assert NETWORK in ("local", "default", "relay")
BIN = Path(os.environ.get("TETRA_BIN", "target/debug/tetra-mesh")).resolve()


def available_port(kind):
    with socket.socket(type=kind) as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def until(check, message, seconds=50):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        if check():
            return
        time.sleep(0.5)
    raise AssertionError(message)


def stop(process):
    if process and process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=6)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()


class Machine:
    def __init__(self, root, name):
        self.name = name
        self.base = root / name
        self.mesh = self.base / "mesh"
        self.env = dict(os.environ, T3CODE_HOME=str(self.base), TETRA_MESH_HOME=str(self.mesh))
        self.port = available_port(socket.SOCK_DGRAM)
        self.tcp = available_port(socket.SOCK_STREAM)
        self.server = None
        self.daemon = None
        settings = self.base / "userdata/settings.json"
        settings.parent.mkdir(parents=True)
        settings.write_text(json.dumps({"linkedEnvironmentsEnabled": True, "environmentName": name}))

    def start_server(self):
        self.server = subprocess.Popen(
            ["t3", "serve", "--base-dir", str(self.base), "--host", "127.0.0.1", "--port", str(self.tcp)],
            cwd=self.base, env=self.env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        until(lambda: (self.base / "userdata/server-runtime.json").exists(), "T3 startup failed")

    def cli(self, *args, key=None, refuse=False):
        result = subprocess.run([BIN, *args], env=self.env, input=key or "", text=True,
                                capture_output=True, timeout=50)
        assert (result.returncode != 0) == refuse, (self.name, args, result.stderr)
        return result.stdout.strip()

    def enroll(self, key=None, refuse=False):
        network = {"local": ["--local-port", str(self.port)], "relay": ["--relay-only"], "default": []}
        return self.cli("join" if key else "init", "--name", self.name,
                        "--full-access", "--no-service", *network[NETWORK], key=key, refuse=refuse)

    def run(self):
        self.daemon = subprocess.Popen([BIN, "run"], env=self.env)

    def status(self):
        return json.loads(self.cli("status", "--json"))["peers"]

    def peer(self, name):
        return next((p for p in self.status() if p["name"] == name), {})

    def links(self):
        return json.loads(subprocess.check_output(["t3", "environment", "list", "--json"], env=self.env))

    def sessions(self):
        return json.loads(subprocess.check_output(["t3", "auth", "session", "list", "--json"], env=self.env))

    def check_mcp(self, name):
        peer = self.peer(name)
        remote = peers[name]
        local_id = remote.peer(self.name)["id"]
        handle = json.loads((remote.mesh / "sessions.json").read_text())[local_id]["handle"]
        headers = {"Authorization": "Bearer " + handle, "Content-Type": "application/json",
                   "Accept": "application/json, text/event-stream"}

        def call(method, params):
            data = {"jsonrpc": "2.0", "id": 1, "method": method, "params": params}
            req = urllib.request.Request(peer["url"] + "/mcp", json.dumps(data).encode(), headers)
            with urllib.request.urlopen(req, timeout=12) as response:
                if response.headers.get("mcp-session-id"):
                    headers["mcp-session-id"] = response.headers["mcp-session-id"]
                raw = response.read().decode()
                if raw.startswith(("event:", "data:")):
                    raw = raw.split("data:", 1)[1]
                result = json.loads(raw)["result"]
                assert not result.get("isError"), method
                return result

        init = call("initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                                   "clientInfo": {"name": "mesh-test", "version": "1"}})
        headers["mcp-protocol-version"] = init["protocolVersion"]
        for tool, args in [("t3_project_list", {}), ("t3_thread_list", {"allProjects": True})]:
            call("tools/call", {"name": tool, "arguments": args})
        try:
            urllib.request.urlopen(peer["url"] + "/api/config", timeout=5)
        except urllib.error.HTTPError as error:
            assert error.code == 403
        else:
            raise AssertionError("unrelated endpoint exposed")


def connected(a, b):
    paths = {"local": ["direct"], "relay": ["relay"], "default": ["direct", "relay"]}
    for src, dest in [(a, b), (b, a)]:
        peer = src.peer(dest.name)
        if peer.get("link") != "linked" or peer.get("path") not in paths[NETWORK]:
            return False
    return True


def scenario(a, b, c):
    for machine in (a, b, c):
        machine.start_server()
    key = a.enroll()
    a.run()
    until(lambda: a.cli("status").startswith("running"), "owner offline")
    if NETWORK != "local":
        time.sleep(4)
    b.enroll(key)
    b.run()
    until(lambda: connected(a, b), "first pairing failed")
    assert a.links()[0]["status"] == "reachable"
    assert b.links()[0]["access"] == "full-access"
    a.check_mcp("bravo")
    print("Two T3 servers paired and remote project and thread lists returned", flush=True)
    rotated = a.cli("rotate")
    assert key != rotated
    c.enroll(key, refuse=True)
    c.enroll(rotated)
    c.run()
    until(lambda: connected(a, c) and connected(b, c), "peer discovery failed")
    for node in (a, b, c):
        links = node.links()
        expected = {(p.base / "userdata/environment-id").read_text().strip() for p in (a, b, c) if p != node}
        assert len(links) == 2 and {link["environmentId"] for link in links} == expected
        assert all(link["access"] == "full-access" and link["status"] == "reachable" for link in links)
        assert all(not p["desktopAllowed"] and not p["desktopUrl"] for p in node.status())
    print("Three peers linked in all six directions", flush=True)
    stable = b.peer("charlie")["url"]
    stop(a.daemon)
    stop(b.daemon)
    b.run()
    time.sleep(1.5)
    until(lambda: connected(b, c), "restart without owner failed")
    assert b.peer("charlie")["url"] == stable
    b.check_mcp("charlie")
    a.run()
    c.cli("access", "read-only")
    until(lambda: b.peer("charlie").get("access") == "read-only" and
          any(l["access"] == "read-only" for l in b.links()), "access update failed")
    b.check_mcp("charlie")
    print("Offline owner, restart, stable ports and access update passed", flush=True)
    a.cli("revoke", "charlie")
    until(lambda: len(b.status()) == 2 and len(a.links()) == len(b.links()) == 1
          and len(a.sessions()) == len(b.sessions()) == 1, "revocation cleanup failed")
    assert a.cli("key") != rotated
    stop(b.daemon)
    b.cli("cleanup")
    assert not b.links() and not b.sessions()
    print("Revocation and cleanup passed", flush=True)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="tetra-mesh-") as temp:
        peers = {name: Machine(Path(temp), name) for name in ("alpha", "bravo", "charlie")}
        try:
            scenario(*peers.values())
        except Exception:
            for machine in peers.values():
                if (machine.mesh / "state.json").exists():
                    print(machine.cli("status"), flush=True)
            raise
        finally:
            for machine in peers.values():
                stop(machine.daemon)
                stop(machine.server)
