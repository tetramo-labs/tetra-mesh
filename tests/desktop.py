"""Pair via the exact app link sent to the desktop, with disposable T3 servers."""
import base64
import json
import os
import socket
import subprocess
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

from mesh import Machine, connected, stop, until


def get(url, token=None, body=None):
    headers = {"Authorization": f"Bearer {token}"} if token else {}
    with urllib.request.urlopen(urllib.request.Request(url, body, headers), timeout=5) as response:
        return json.load(response)


def exchange(base, code):
    form = urllib.parse.urlencode({
        "grant_type": "urn:ietf:params:oauth:grant-type:token-exchange",
        "subject_token": code,
        "subject_token_type": "urn:t3:params:oauth:token-type:environment-bootstrap",
        "requested_token_type": "urn:ietf:params:oauth:token-type:access_token",
    })
    return get(base + "/oauth/token", body=form.encode())["access_token"]


def check_websocket(base, token):
    ticket = get(base + "/api/auth/websocket-ticket/rpc", token, b"")["ticket"]
    endpoint = urllib.parse.urlsplit(base)
    key = base64.b64encode(os.urandom(16)).decode()
    request = (f"GET /ws?orchestrationProtocol=2&{urllib.parse.urlencode({'wsTicket': ticket})} HTTP/1.1\r\n"
               f"Host: {endpoint.netloc}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n"
               f"Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n")
    with socket.create_connection((endpoint.hostname, endpoint.port), timeout=5) as sock:
        sock.sendall(request.encode())
        line = sock.makefile("rb").readline()
        assert line.startswith(b"HTTP/1.1 101 "), line


def read_prompt(file, n):
    until(lambda: file.exists() and len(file.read_text().splitlines()) >= n, "no pairing prompt")
    line = file.read_text().splitlines()[n - 1]
    link = urllib.parse.urlsplit(line.removeprefix('open location "').removesuffix('"'))
    assert (link.scheme, link.netloc) == ("t3code", "pair")
    pairing = urllib.parse.urlsplit(urllib.parse.parse_qs(link.query)["pairingUrl"][0])
    assert pairing.hostname == "127.0.0.1" and pairing.path == "/pair"
    return f"http://{pairing.netloc}", urllib.parse.parse_qs(pairing.fragment)["token"][0]


def scenario(root, client, host):
    prompts = root / "prompts"
    for name, action in [("osascript", "cat"), ("xdg-open", 'echo "$1"')]:
        opener = root / name
        opener.write_text(f'#!/bin/sh\n{action} >> "$TEST_PROMPTS"\n')
        opener.chmod(0o700)
    client.env.update(PATH=str(root) + os.pathsep + client.env["PATH"], TEST_PROMPTS=str(prompts))
    client.start_server()
    host.start_server()
    key = client.enroll()
    client.run()
    until(lambda: client.cli("status").startswith("running"), "owner offline")
    host.cli("join", "--name", host.name, "--no-service", "--local-port", str(host.port),
             "--full-access", "--allow-desktop", client.name, key=key)
    host.run()
    until(lambda: connected(client, host), "agent links failed")
    original = client.links()[0]
    host.cli("desktop", "allow", "unknown", refuse=True)
    assert not client.peer(host.name)["desktopUrl"] and not prompts.exists()
    assert host.peer(client.name)["desktopAllowed"]
    client.cli("desktop", "enable")
    base, code = read_prompt(prompts, 1)
    agent = client.peer(host.name)
    until(lambda: client.peer(host.name)["desktopUrl"] == base, "missing desktop route")
    assert base != agent["url"]
    assert get(base + "/.well-known/t3/environment")["environmentId"] == original["environmentId"]
    try:
        exchange(agent["url"], code)
    except urllib.error.HTTPError as e:
        assert e.code == 403
    else:
        raise AssertionError("agent gateway accepted a desktop exchange")
    token = exchange(base, code)
    assert get(base + "/api/auth/session", token)["authenticated"]
    check_websocket(base, token)
    until(lambda: "prompt sent" in client.peer(host.name)["desktop"], "missing delivery status")
    assert code not in client.cli("status", "--json")
    print("Native pairing URL, session, WebSocket upgrade and agent isolation passed", flush=True)
    host.cli("desktop", "allow", client.name)
    stop(client.daemon)
    client.run()

    def resumed():
        if not connected(client, host) or client.peer(host.name)["desktopUrl"] != base:
            return False
        try:
            return get(base + "/api/auth/session", token)["authenticated"]
        except OSError:
            return False

    until(resumed, "route lost")
    assert get(base + "/api/auth/session", token)["authenticated"]
    time.sleep(2)
    assert len(prompts.read_text().splitlines()) == 1
    client.cli("desktop", "retry", host.name)
    retry_base, retry_code = read_prompt(prompts, 2)
    assert retry_base == base and retry_code != code
    manual = host.cli("desktop", "code", client.name)
    assert manual != retry_code
    assert get(base + "/api/auth/session", exchange(base, manual))["authenticated"]
    print("Restart, port stability, prompt deduplication, retry and Add route passed", flush=True)
    host.cli("desktop", "deny", client.name)
    host.cli("desktop", "code", client.name, refuse=True)
    until(lambda: not client.peer(host.name)["desktopUrl"] and connected(client, host), "route not withdrawn")
    until(lambda: len(host.sessions()) == 1, "desktop session not revoked")
    assert client.links()[0]["linkedAt"] == original["linkedAt"]
    outstanding = json.loads(subprocess.check_output(["t3", "auth", "pairing", "list", "--json"], env=host.env))
    assert not any(p["label"].startswith("t3-mesh desktop") for p in outstanding)
    host.cli("desktop", "allow", client.name)
    assert read_prompt(prompts, 3)[0] == base
    client.cli("desktop", "disable")
    until(lambda: not client.peer(host.name)["desktopUrl"], "client did not close listener")
    with socket.socket() as sock:
        assert sock.connect_ex(("127.0.0.1", urllib.parse.urlsplit(base).port)) != 0
    print("Revocation, disabled listener and independent agent access passed")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="t3-desktop-") as d:
        machines = [Machine(Path(d), name) for name in ("laptop", "server")]
        try:
            scenario(Path(d), *machines)
        finally:
            for machine in machines:
                stop(machine.daemon)
                stop(machine.server)
