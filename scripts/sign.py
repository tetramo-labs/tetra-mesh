import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tomllib

root = Path(__file__).resolve().parents[1]
directory = Path(sys.argv[1]).resolve()
key = Path(sys.argv[2]).expanduser()
version = tomllib.loads((root / "Cargo.toml").read_text())["package"]["version"]
public = subprocess.check_output(["openssl", "pkey", "-in", key, "-pubout", "-outform", "DER"])
if public[-32:].hex() != (root / "release.pub").read_text().strip():
    raise SystemExit("Signing key does not match release.pub")
hashes = {}
for system in ("macos", "linux"):
    for arch in ("arm64", "x86_64"):
        asset = directory / f"tetra-mesh-{system}-{arch}"
        hashes[asset.name] = hashlib.sha256(asset.read_bytes()).hexdigest()
manifest = directory / "manifest.json"
manifest.write_text(json.dumps({"version": version, "sha256": hashes}, sort_keys=True, indent=2) + "\n")
subprocess.run(["openssl", "pkeyutl", "-sign", "-rawin", "-inkey", key,
                "-in", manifest, "-out", directory / "manifest.sig"], check=True)
