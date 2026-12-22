import json
import os
import subprocess
import tempfile
from pathlib import Path

from mesh import Machine, connected, stop, until

BIN = Path(os.environ.get("TETRA_BIN", "target/debug/tetra-mesh")).resolve()


def upgrade(owner, old):
    owner.start_server()
    old.start_server()
    key = owner.enroll()
    owner.run()
    old.enroll(key)
    old.run()
    until(lambda: connected(owner, old), "initial links failed")
    original = owner.peer(old.name)
    link = owner.links()[0]
    stop(owner.daemon)
    (owner.mesh / "mesh.sock").unlink(missing_ok=True)
    state = owner.mesh / "state.json"
    data = json.loads(state.read_text())
    for name in ("t3_enabled", "t3_grants", "services"):
        data.pop(name, None)
    state.write_text(json.dumps(data))
    home = owner.base / ".t3-mesh"
    owner.mesh.rename(home)
    owner.mesh = home
    owner.env["HOME"] = str(owner.base)
    del owner.env["TETRA_MESH_HOME"]
    owner.daemon = subprocess.Popen([BIN, "run"], env=owner.env)
    until(lambda: (home / "mesh.sock").exists() and connected(owner, old), "upgrade failed")
    assert original["url"] == owner.peer(old.name)["url"]
    assert link["linkedAt"] == owner.links()[0]["linkedAt"]
    assert subprocess.check_output([BIN, "key"], env=owner.env, text=True).strip() == key
    assert json.loads(subprocess.check_output([BIN, "status", "--json"], env=owner.env))["t3Enabled"]
    print("Legacy profile, invite, T3 link and stable route survived upgrade")


with tempfile.TemporaryDirectory(dir="/tmp") as temp:
    peers = [Machine(Path(temp), name) for name in ("owner", "other")]
    try:
        upgrade(*peers)
    finally:
        for peer in peers:
            stop(peer.daemon)
            stop(peer.server)
