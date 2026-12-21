import json
import subprocess
import tempfile
import time
from pathlib import Path

from mesh import Machine, stop, until


def check_existing_link(a, b):
    a.start_server()
    b.start_server()
    code = json.loads(subprocess.check_output(
        ["t3", "auth", "pairing", "create", "--json", "--scope", "orchestration:read"], env=b.env
    ))["credential"]
    subprocess.run(["t3", "environment", "link", "--from", "-", "--access", "read-only"],
                   text=True, input=f"http://127.0.0.1:{b.tcp} {code}\n", env=a.env,
                   check=True, stdout=subprocess.DEVNULL)
    old = a.links()[0]
    key = a.enroll()
    a.run()
    until(lambda: a.cli("status").startswith("running"), "owner offline")
    b.enroll(key)
    b.run()
    until(lambda: a.peer("bravo").get("link") == "existing link preserved"
          and b.peer("alpha").get("link") == "linked", "existing link not preserved")
    a.cli("revoke", "bravo")
    time.sleep(3)
    stop(a.daemon)
    a.cli("cleanup")
    current = a.links()[0]
    assert all(current[k] == old[k] for k in ("linkedAt", "urls", "access", "environmentId"))
    print("Manual T3 link survived pairing, revocation and cleanup")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="t3-preserve-") as root:
        machines = [Machine(Path(root), name) for name in ("alpha", "bravo")]
        try:
            check_existing_link(*machines)
        finally:
            for machine in machines:
                stop(machine.daemon)
                stop(machine.server)
