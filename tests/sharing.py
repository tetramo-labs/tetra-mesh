import base64
import hashlib
import http.server
import json
import os
import select
import socket
import subprocess
import tempfile
import threading
import urllib.request
from pathlib import Path

from mesh import Machine, stop, until

BIN = Path(os.environ.get("TETRA_BIN", "target/debug/tetra-mesh")).resolve()


class Device(Machine):
    def call(self, *args, data=b"", fail=False):
        result = subprocess.run([BIN, *args], env=self.env, input=data,
                                capture_output=True, timeout=25)
        assert bool(result.returncode) == fail, (args, result.stderr)
        return result.stdout

    def enroll(self, key=None):
        key = self.call("join" if key else "init", "--name", self.name, "--no-service",
                        "--local-port", str(self.port), data=key or b"")
        self.run()
        return key

    def start(self, *args, **options):
        return subprocess.Popen([BIN, *args], env=self.env, **options)

    def run(self):
        self.daemon = self.start("run")
        until(lambda: (self.mesh / "mesh.sock").exists() and
              json.loads(self.call("status", "--json"))["running"], "start failed")


class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path == "/socket":
            key = self.headers["Sec-WebSocket-Key"] + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
            self.protocol_version = "HTTP/1.1"
            self.send_response(101)
            self.send_header("Upgrade", "websocket")
            self.send_header("Connection", "Upgrade")
            self.send_header("Sec-WebSocket-Accept", base64.b64encode(hashlib.sha1(key.encode()).digest()).decode())
            self.end_headers()
            self.wfile.write(b"\x81\x06remote")
            self.rfile.read(2)
            self.close_connection = True
            return
        if self.path == "/hold":
            return
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b'{"data":[{"id":"tiny"}]}' if self.path == "/v1/models" else b"remote")

    def log_message(self, *args):
        pass


def desktop_socket(device, request, peer):
    stream = socket.socket(socket.AF_UNIX)
    stream.settimeout(6)
    stream.connect(str(device.mesh / "mesh.sock"))
    data = json.dumps({request: {"peer": device.peer(peer)["id"]}}).encode()
    stream.sendall(len(data).to_bytes(4, "big") + data)
    return stream


def check_desktop(host, user, third):
    with desktop_socket(host, "AcceptDesktop", "user") as server:
        until(lambda: user.peer("host").get("tetramote"), "desktop not announced")
        assert not third.peer("host")["tetramote"]
        with desktop_socket(third, "ConnectDesktop", "host") as denied:
            assert denied.recv(1) == b""
        with desktop_socket(user, "ConnectDesktop", "host") as viewer:
            for stream in (viewer, server):
                with stream.makefile("rb", buffering=0) as reader:
                    size = int.from_bytes(reader.read(4), "big")
                    assert json.loads(reader.read(size)) == {"Ready": "tcp"}
            viewer.sendall(b"input")
            assert server.recv(5) == b"input"
            server.sendall(b"frame")
            assert viewer.recv(5) == b"frame"
            server.close()
            assert viewer.recv(1) == b""
    with desktop_socket(user, "ConnectDesktop", "host") as expired:
        assert expired.recv(1) == b""
    print("Desktop discovery, identity checks, bidirectional streams and withdrawal passed", flush=True)


def check(host, user, third, server):
    key = host.enroll()
    user.enroll(key)
    third.enroll(key)
    assert json.loads(host.call("services", "--json")) == []
    port = str(server.server_port)
    host.call("enable", "web", "--port", port, "--allow", "user")
    host.call("enable", "ai", "--port", port, "--allow", "user")
    host.call("enable", "files", "--allow", "user")
    host.call("enable", "ssh", "--port", port, "--allow", "user")
    host.call("enable", "web", "--port", "8", fail=True)
    host.call("enable", "foo", "--port", "0", fail=True)
    host.call("enable", "files", "--allow", "nobody", fail=True)
    host.call("enable", "tetramote", data=b"https://remote.tetramote.com/#id=" + b"a"*64 + b"&secret=" + b"b"*32, fail=True)
    guest = b"https://remote.tetramote.com/#id=" + b"a"*64 + b"&secret=guest-" + b"b"*32 + b"&name=Host"
    host.call("enable", "tetramote", "--allow", "user", data=guest)
    assert guest not in host.call("services", "--json")
    until(lambda: len(user.peer("host").get("services", {})) == 5 and
          third.peer("host").get("path") == "direct", "missing service catalog")
    assert third.peer("host")["services"] == {}
    assert not user.peer("host")["url"]
    check_desktop(host, user, third)
    if os.environ.get("TETRAMOTE_REPO"):
        env = dict(os.environ, TETRAMOTE_PROFILE="mesh-test", CARGO_BUILD_JOBS="2",
                   TEST_HOST_SOCKET=str(host.mesh / "mesh.sock"), TEST_HOST_ID=user.peer("host")["id"],
                   TEST_VIEWER_SOCKET=str(user.mesh / "mesh.sock"), TEST_VIEWER_ID=host.peer("user")["id"])
        subprocess.run(["cargo", "test", "--locked", "--test", "session", "mesh_with_live_daemons", "--", "--ignored"],
                       cwd=Path(env["TETRAMOTE_REPO"]) / "core", env=env, check=True, timeout=240)
    assert b"guest-" not in user.call("status", "--json")
    third.call("connect", "host", "web", fail=True)
    user.call("connect", "host", port, fail=True)
    request = b"GET / HTTP/1.0\r\n\r\n"
    assert user.call("connect", "host", "ssh", data=request).endswith(b"remote")
    print("Generic enrollment, filtered discovery and SSH transport passed", flush=True)
    for name in ("empty", "large.bin"):
        file = user.base / name
        file.write_bytes(os.urandom(270003) if name == "large.bin" else b"")
        third.call("send", "host", file, fail=True)
        user.call("send", "host", file)
        saved = host.mesh / "inbox" / host.peer("user")["id"] / name
        assert saved.read_bytes() == file.read_bytes() and (saved.stat().st_mode & 0o077) == 0
        file.write_bytes(b"changed")
        user.call("send", "host", file, fail=True)
        assert saved.read_bytes() != b"changed"
    user.call("send", "host", user.base, fail=True)
    print("File integrity, empty files, permissions and overwrite refusal passed", flush=True)
    forwarded = user.start("forward", "host", "web", stdout=subprocess.PIPE)
    try:
        url = forwarded.stdout.readline().decode().strip()
        assert url.startswith("http://127.0.0.1:")
        assert urllib.request.urlopen(url, timeout=4).read() == b"remote"
        addr = ("127.0.0.1", int(url.split(":")[-1]))
        with socket.create_connection(addr, timeout=6) as sock:
            sock.sendall(b"GET /hold HTTP/1.1\r\n")
            live = user.start("connect", "host", "ssh", stdin=subprocess.PIPE, stdout=subprocess.PIPE)
            live.stdin.write(b"GET / HTTP/1.0\r\n")
            live.stdin.flush()
            host.call("deny", "web", "user")
            try:
                assert not sock.recv(10)
                out, _ = live.communicate(input=b"\r\n", timeout=8)
                assert out.endswith(b"remote")
            finally:
                stop(live)
        user.call("connect", "host", "web", fail=True)
        host.call("allow", "web", "user")
        until(lambda: "web" in user.peer("host").get("services", {}), "restore grant")
    finally:
        stop(forwarded)
    stop(host.daemon)
    host.run()
    until(lambda: host.peer("user").get("path") == "direct", "restart failed")
    assert user.call("connect", "host", "web", data=request).endswith(b"remote")
    print("Live revocation, grant restoration, forwarding and persistence passed", flush=True)
    opener = user.base / ("osascript" if os.uname().sysname == "Darwin" else "xdg-open")
    opened = user.base / "opened"
    opener.write_text('#!/bin/sh\nif [ "$1" = "-" ]; then cat; else echo "$1"; fi > "' + str(opened) + '"\n')
    opener.chmod(0o700)
    user.env["PATH"] = str(user.base) + ":" + user.env["PATH"]
    user.call("open", "host", "tetramote")
    assert "tetramote://remote.tetramote.com/#" in opened.read_text() and "guest-" in opened.read_text()
    third.call("open", "host", "tetramote", fail=True)
    print("Tetramote guest link and permission checks passed", flush=True)
    if os.environ.get("GLASSLY_CLI"):
        check_glassly(user)
    if os.environ.get("GLASSLY_NATIVE_CLI"):
        check_glassly_native(user)
    host.call("enable", port, "--allow", "user")
    assert user.call("connect", "host", port, data=request).endswith(b"remote")
    host.call("disable", port)
    host.call("disable", "web")
    user.call("connect", "host", "web", fail=True)
    with desktop_socket(host, "AcceptDesktop", "user") as server:
        until(lambda: user.peer("host").get("tetramote"), "desktop not announced")
        with desktop_socket(user, "ConnectDesktop", "host") as viewer:
            for stream in (viewer, server):
                size = int.from_bytes(stream.recv(4, socket.MSG_WAITALL), "big")
                assert json.loads(stream.recv(size, socket.MSG_WAITALL)) == {"Ready": "tcp"}
            host.call("revoke", "user")
            assert viewer.recv(1) == b""
            assert server.recv(1) == b""
            print("Revoking membership closed the active desktop session", flush=True)
    until(lambda: not host.peer("user"), "revoked member retained")
    user.call("connect", "host", "ssh", fail=True)


def check_glassly_native(user):
    cli = Path(os.environ["GLASSLY_NATIVE_CLI"]).resolve()
    env = dict(user.env, HOME=str(user.base), TETRA_MESH_HOME=str(user.mesh))
    args = ["bun", cli, "link"]
    listing = subprocess.check_output([*args, "mesh"], env=env, timeout=15)
    assert b"mesh://host/web" in listing and b"mesh://host/ssh" not in listing
    bridge = subprocess.Popen([*args, "--service", "gterm=", "--service", "notes=mesh://host/web",
                               "--ai-url", "mesh://host/ai"], env=env, stdout=subprocess.PIPE,
                              stderr=subprocess.PIPE)
    try:
        for line in bridge.stdout:
            if b"Or paste this link there:" in line:
                link = line.split(b"there: ")[1].strip()
                break
        else:
            raise AssertionError(bridge.stderr.read()[:500])
        state = json.loads((user.base / ".glassly/link/state.json").read_text())
        assert state["services"]["notes"]["url"] == "mesh://" + user.peer("host")["id"] + "/web"
        subprocess.run(["bun", Path(__file__).with_name("phone.ts"), cli.parents[2]],
                       input=link, check=True, timeout=30)
        print("Native Glassly Link pairing, pinned Mesh service grant and AI passed", flush=True)
    finally:
        stop(bridge)


def check_glassly(user):
    cli = Path(os.environ["GLASSLY_CLI"]).resolve()
    args = ["glassly", "--executable", cli, "--share", "notes=host/web", "--ai", "host/ai"]
    bridge = user.start(*args, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    try:
        for line in bridge.stdout:
            if b"Or paste this link there:" in line:
                link = line.split(b"there: ")[1].strip()
                break
        else:
            raise AssertionError(bridge.stderr.read()[:500])
        profile = user.mesh / "glassly/.glassly/link/state.json"
        state = json.loads(profile.read_text())
        assert list(state["services"]) == ["notes"] and state.get("messages") is None
        assert urllib.request.urlopen(state["services"]["notes"]["url"], timeout=5).read() == b"remote"
        assert b"tiny" in urllib.request.urlopen(state["ai"]["url"] + "/models", timeout=5).read()
        subprocess.run(["bun", Path(__file__).with_name("phone.ts"), cli.parents[2]],
                       input=link, check=True, timeout=30)
        print("Glassly Link phone pairing, per-app grant and AI bridge passed", flush=True)
    finally:
        stop(bridge)
        assert select.select([bridge.stdout], [], [], 5)[0], "Glassly child still running"
        assert len(bridge.stdout.read()) < 65536


with tempfile.TemporaryDirectory(prefix="tetra-", dir="/tmp") as temp:
    peers = [Device(Path(temp), name) for name in ("host", "user", "third")]
    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            check(*peers, server)
        finally:
            for device in peers:
                stop(device.daemon)
