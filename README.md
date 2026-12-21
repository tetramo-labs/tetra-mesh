# t3-mesh

Link personal T3 Code hosts over Iroh with one reusable enrollment key. Each machine connects to every other member and creates its own outgoing [T3 Linked Environments](https://t3.codes/docs/remote-access) links. T3 Connect is optional. You can keep using it on a host you reach from your phone.

## Get started

On each Mac or Linux host, start T3 Code and check that `t3 environment link --help` supports `--from` and `--access`. Enable **Settings → Labs → Linked environments** on versions that have the switch. This project was tested against T3 CLI 0.1.15.

Install from GitHub with Rust 1.94 or newer. Keep Cargo's bin directory on your PATH.

```sh
cargo install --git https://github.com/tetramo-labs/t3-mesh.git --locked -j 2
```

Choose one machine to manage membership. Run this there and save the printed `t3m_` key in a password manager.

```sh
t3-mesh init --name studio
```

On each additional machine, run the following command and paste the same key at the hidden prompt. Give each machine a unique name or omit the name to use the hostname.

```sh
t3-mesh join --name laptop
t3-mesh status
t3 environment list --json
```

The key also works on stdin and as a positional argument. Prefer the prompt or stdin because arguments can appear in shell history and process listings. Anyone holding the key can enroll a machine and receive each host's configured access.

Both setup commands install a per-user background service by default. Start T3 separately and keep it running. For a foreground setup, add `--no-service` to init or join and then run `t3-mesh run`. The owner must be reachable to enroll new members. Existing peers can restart and talk to each other while the owner is offline.

## Automatic startup

`init` and `join` install and start the service. If you already enrolled, run these commands after upgrading or to repair startup. Your identity, key and existing links stay in place.

```sh
t3-mesh up
t3-mesh service status
```

On macOS, a per-user LaunchAgent starts Mesh at login and restarts it if it exits. After a reboot, sign in to that account. On Linux, Mesh enables a systemd user service and asks logind to enable lingering so it starts at boot and stays up after logout. Lingering applies to all services for that account and remains enabled after uninstall. If your system requires an administrator, run `sudo loginctl enable-linger "$(id -un)"` once, then run `t3-mesh up` as your regular user.

T3 Code runs separately. Its server must also be running for linked agents to work. Mesh reconnects when T3 Code becomes available.

## Manage the mesh

| Command | Effect |
| --- | --- |
| `t3-mesh status --json` | Show member IDs, T3 environment IDs, loopback ports, route types and link state. |
| `t3-mesh key` | Print the current enrollment key on the owner. |
| `t3-mesh rotate` | Replace the owner's key. Enrolled machines stay trusted. |
| `t3-mesh revoke laptop` | Remove a name or full endpoint ID on the owner, ban that identity and rotate the join key. |
| `t3-mesh access read-only` | Change what all other members may do on this machine. The mesh replaces affected links. |
| `t3-mesh up` | Install or repair automatic startup on an enrolled machine. |
| `t3-mesh service status` | Check service state and startup settings. |
| `t3-mesh service install` | Register the current binary and profile, and start it. Repeat if the executable moves. |
| `t3-mesh service start` | Start the installed service. |
| `t3-mesh service restart` | Reload the installed binary. |
| `t3-mesh service stop` | Stop the service. |
| `t3-mesh service uninstall` | Stop and remove the service. Keep local identity and links. |
| `t3-mesh cleanup` | With the mesh stopped and T3 running, remove managed outgoing links and revoke mesh-issued incoming sessions. |

The incoming access default is `approval-required`. Setup accepts `--access read-only`, `approval-required`, `auto-accept-edits`, `auto` or `full-access`. Use full access only when every member should have that authority. Approval-required and automatic modes use T3's orchestration read and operate scopes. Read-only uses orchestration read. Full access requests T3's standard pairing scopes.

To retire a machine, revoke it on the owner, then uninstall its service and run cleanup on that machine. To retire the whole mesh, uninstall and clean up each host. Restarting an enrolled daemon resumes automatic linking. Keep the owner's state backed up securely. Losing it requires creating a new mesh.

## Network and trust

- A key carries the owner's public Iroh endpoint ID and a random 128-bit invitation secret. Every machine generates its own persistent identity. The owner signs versioned membership lists and peers exchange changes over authenticated Iroh connections using `t3-mesh/1`. The current limit is 128 members. Every pair maintains two directional links, so traffic and session counts grow quickly.
- Updates propagate as peers connect. **An offline or partitioned peer can still trust a removed machine until it receives the new list.** Keep the owner online until the remaining machines show the new revision. Revocation cannot cancel work that has already started or remove independently granted T3 access.
- The default uses [Iroh](https://github.com/n0-computer/iroh) discovery and relay services. Use `--relay-only` to disable direct IP paths or `--relay https://your-relay.example` to select your own Iroh relay. Custom relays still use Iroh's default address lookup. The optional `--local-port` mode is for isolated loopback tests only.
- Each peer gets a stable listener on `127.0.0.1` in the range 43001–43999. Only T3 metadata, linked OAuth, MCP and linked thread read routes pass through. The target supplies its own short-lived pairing code and keeps the real T3 bearer token locally. The calling T3 server receives a random handle bound to that peer. T3 still enforces scopes and access limits.
- The mesh connects agents and supports linked thread reads. Pair your client separately for full desktop or mobile interaction. Mesh membership does not publish a T3 Connect host, add mobile push, or expose a general web, terminal or TCP proxy.
- State defaults to `~/.t3-mesh`. Set `--home` or `T3_MESH_HOME` to select a private directory. Identity, enrollment secrets and T3 sessions are stored in owner-only files on disk. Protect these files and backups as credentials. The mesh uses the T3 data root from `--base-dir`, `T3CODE_HOME` or `~/.t3`. Use `--t3` to select another CLI.

## Troubleshooting

The daemon polls peers every five seconds and rechecks T3 links after state changes and about once per minute. Allow time for discovery and pairing. If a join was interrupted, retry with the same name and key. The pending identity is reused.

- **Existing link preserved** means T3 already knows this environment through an independent link. The mesh leaves it alone. To switch deliberately, forget that link in T3 while the mesh is running and wait for the next check.
- **Port in use** means the saved port is occupied. Free it and the daemon will retry. A stable port keeps T3's saved URL valid.
- **Offline** means the remote daemon or Iroh route is unavailable. Check the other machine's service and its network. For T3 errors, check the Labs switch on both hosts and run `t3 environment list --json`.
- On macOS the user LaunchAgent writes to `~/.t3-mesh/daemon.log`. On Linux use `journalctl --user -u t3-mesh`. A systemd user manager is required for the Linux service. Only one service profile is installed per user. Use foreground mode for additional profiles.

## Verification

```sh
cargo fmt --check
cargo clippy --locked --all-targets -j 2 -- -D warnings
cargo test --locked -j 2
cargo build --locked -j 2
python3 tests/service.py
python3 tests/mesh.py
python3 tests/existing.py
```

The service test uses simulated service managers in a temporary directory. The other Python tests require the T3 CLI. They start separate T3 servers with disposable data roots and loopback-only Iroh endpoints. They exercise pairing, MCP project and thread reads, rotation, restart, access changes, revocation, cleanup and preservation of manual links. For public Iroh discovery use `MESH_NETWORK=default python3 tests/mesh.py`. To require relays use `MESH_NETWORK=relay python3 tests/mesh.py`.

## License

[MIT](LICENSE) © 2026 Tetramo, Inc.
