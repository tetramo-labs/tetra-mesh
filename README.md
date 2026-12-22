# Tetra Mesh

Share services between your Macs and Linux computers over [Iroh](https://iroh.computer). Enroll each device once, then choose which peers can use each service. Connections go direct when possible and use encrypted relays when needed.

Tetra Mesh includes a background daemon, a CLI, a Rust client, and integrations for T3 Code, Glassly Link and Tetramote. You can use SSH, share a development server or send a file without installing any of those apps.

## Install

Use Rust 1.94 or newer and put Cargo's bin directory on your PATH.

```sh
cargo install --git https://github.com/tetramo-labs/tetra-mesh.git --locked -j 2
```

### Update an installed copy

Run `tetra-mesh update --check` to see whether a newer stable version is available. Run `tetra-mesh update` to install it for the current machine. Updates are manual. The updater replaces only the installed `tetra-mesh` executable.

The updater uses curl over HTTPS to fetch the latest GitHub release manifest, verifies its signature against the built-in release key, checks the platform binary's SHA-256 digest and runs its version check. It refuses downgrades. On macOS and Linux the updater restarts a running managed daemon and waits for it to report the new version. A failed installation or restart triggers rollback. Peers may briefly disconnect. Stopped daemons stay stopped. For a foreground daemon use `--no-restart` and restart it yourself.

Use `--force` to reinstall the current version. For an offline update, download `manifest.json`, `manifest.sig` and the matching platform binary together, then run `tetra-mesh update --from DIRECTORY`. Linux release binaries require glibc 2.34 or newer. Use the source install on older systems.

### Upgrading an existing service

Version 0.2.2 ships a single CLI, `tetra-mesh`. If your service still runs the old executable, run these commands from the account that installed the service.

```sh
tetra-mesh up
tetra-mesh service status
tetra-mesh status
```

The service now launches `tetra-mesh`. Check the service before removing an old `t3-mesh` executable left by a previous installer. A custom system-wide unit needs its own `ExecStart` updated. Existing service names and enrolled `~/.t3-mesh` profiles can stay in place. For a custom profile use `--home` or `TETRA_MESH_HOME`.

## Create a mesh

On the owner, run `tetra-mesh init --name studio`. Save the reusable enrollment key in a password manager. On a second device, run `tetra-mesh join --name laptop` and paste the key at the hidden prompt. Run `tetra-mesh status` to check connectivity. Use a different name for each device.

Both commands install the background service. Use `--no-service` and run `tetra-mesh run` for foreground use. The owner must be reachable for enrollment. Existing members can continue talking while it is offline.

Anyone holding the key can join, view the member roster and use services open to all members. Rotate a disclosed key and revoke unknown members. The join command also accepts the key on stdin. Positional keys can appear in shell history.

### Join a trusted T3 network

With T3 Code running and linked environments enabled, run this on each new machine and paste the owner's mesh key at the hidden prompt.

```sh
tetra-mesh join --full-access
```

This registers the local T3 environment, starts the background service and grants **all current and future members** full agent access to this machine. Agents can run commands and edit files without approval. Each other machine controls its own incoming access. Use `tetra-mesh init --full-access` on the owner when creating a new mesh with the same policy. Check the resulting links with `t3 environment list --json`.

Use this only when you trust every member and keep the join key private. Plain `join` leaves T3 disabled. `--with-t3` enables T3 with no incoming grants. `--access` selects a level for authorized peers and cannot be combined with `--full-access`. Desktop pairing and other services require separate grants. The first `allow t3` or `deny t3` on an all-member policy switches to a list of current members. Future members then need explicit grants.

## Share services

On the studio computer, grant the laptop access to a web server and an SSH server already running locally.

```sh
tetra-mesh enable preview --port 3000 --allow laptop
tetra-mesh enable ssh --allow laptop
tetra-mesh services
```

On the laptop, run `tetra-mesh open studio preview` to open the website in a browser. Keep the command running while you use it. For a specific local port, use `tetra-mesh forward studio preview --port 8080`. Stop the command with Ctrl+C. A numeric name works too. For example, `enable 3000 --allow laptop` registers `port-3000`, which the laptop can open with `open studio 3000`.

For SSH, add the following entry to your SSH config on the laptop. Adjust the command path if needed. Run `ssh studio` using your regular SSH account and key.

```sshconfig
Host studio
    ProxyCommand tetra-mesh connect studio ssh
```

| Service on the host | Target |
| --- | --- |
| `enable ssh` | TCP on 22 |
| `enable ai` | HTTP on 11434 |
| `enable gterm` | WebSocket on 8737 |
| `enable paseo` | WebSocket on 6767 |
| `enable NAME --port PORT` | HTTP, or select `--kind ws` or `--kind tcp` |
| `enable files` | Private file inbox |
| `enable tetramote` | A guest link supplied through stdin |
| `enable t3` | Managed T3 Code agent links with separate desktop permissions |

Use `--port` to override a default port. Repeat `--allow` for multiple peers or grant access later with `tetra-mesh allow preview laptop`. Check `services --json` on the host for grants and `status --json` on the client for the services visible to it. Discovery updates about every five seconds. A listing describes a grant. The underlying application must also be running.

`tetra-mesh deny preview laptop` removes one grant. `tetra-mesh disable preview` removes the service and all its grants. The host checks permissions on every open and closes withdrawn streams on the next check. Changing a target requires disabling it and granting access again.

**Service access is powerful.** Port services forward raw bytes to a host-selected IPv4 loopback port. The protocol labels guide clients and do not filter requests. Share only ports you trust the recipient to use. Keep application authentication enabled. Forwarded loopback ports are reachable by other local processes while open. Use `connect` or the Rust client to avoid opening a TCP listener on the client.

### Files

On the receiver, run `tetra-mesh enable files --allow laptop`. On the laptop, run `tetra-mesh send studio ./report.pdf`. The receiver writes to `inbox/<sender-endpoint-id>/` under its profile. Run `tetra-mesh services` to find the inbox. Transfers accept one regular file up to 1 GiB, reject hidden names and path separators, and never overwrite an existing file. The sender waits for confirmation. There is no aggregate quota. Grant inbox access only to trusted senders.

### Glassly Link

With a Glassly CLI that supports Mesh, run these commands on the computer paired with your phone. In this example, studio has granted that computer access to preview and ai.

```sh
glassly link mesh
glassly link --service preview=mesh://studio/preview --ai-url mesh://studio/ai
```

Link uses your normal phone pairing and miniapp permissions. Each HTTP, WebSocket or AI connection goes through the local Mesh daemon to the selected host. The gateway pins the host ID. Changing a Mesh service target clears its old grants and token. Changing the AI target clears its old key. The phone needs no Mesh enrollment.

#### Separate gateway profile

Use one gateway computer to offer a selection of Mesh services to a phone. Install a Glassly CLI with `glassly link` on the gateway. For example, on studio run `tetra-mesh enable ai --allow laptop` and share the preview server as above. Then run this on the laptop.

```sh
tetra-mesh glassly --share preview=studio/preview --ai studio/ai
```

Scan the QR code in **Glassly → Settings → Computers**. Keep the bridge running. It launches Glassly Link under a separate profile in the Mesh directory. It reuses the phone pairing on subsequent runs. Use `--pair` to add another phone, `--unpair PHONE` to withdraw a pairing, and `--executable PATH` for an alternate Glassly CLI.

Repeat `--share alias=member/service` to combine HTTP and WebSocket services from multiple computers. Glassly exposes them under one computer called **Tetra Mesh**. Miniapps still need Glassly permission for that computer and request the alias through `session.computer.open`. The gateway is trusted to delegate access. An alias remains bound to the selected endpoint ID and service, so an old grant cannot silently follow a reused computer name.

The optional AI target must speak the OpenAI-compatible API at `/v1`. Glassly uses that endpoint for models and completions. The bridge disables local AI discovery, Messages and the default terminal unless you explicitly map a terminal. The reserved Glassly `t3` pairing flow runs on its own host. Use native `glassly link --t3` on that host for this flow.

### Tetramote

With Tetra Mesh 0.2.3 or later and a compatible Tetramote Desktop on both computers, open **Tetra Mesh → Allow remote control** in Tetramote on the host. Verify the viewer's ID and choose **Allow**. On the viewer choose **Connect** under **Tetra Mesh**. The host advertises availability only to that viewer. Mesh carries video, audio and input over its authenticated connection. Revoking access in Tetramote or removing the viewer from Mesh disconnects an active session. These permissions are separate from T3 access.

#### Guest links

Create a **guest link** in Tetramote. Choose the screen or window, expiry and control permissions there. On the host, run `tetra-mesh enable tetramote --allow laptop` and paste the guest link at the hidden prompt. On the laptop, run `tetra-mesh open studio tetramote`. The OS hands the guest link to Tetramote Desktop, which handles the session over its own transport. Permanent pairing links and account keys are rejected.

Denying the Mesh grant stops future retrieval. **Stop the guest link in Tetramote** to invalidate a copy already delivered or end an active session. To replace a link, disable the service and enable it with a fresh guest link.

### Rust client

Use this repository as a Cargo git dependency named `tetra-mesh`. The client communicates over `mesh.sock` in the private profile. Applications running as the same OS user can use that user's grants. The daemon handles identity, peer connections and routing.

```rust
use tetra_mesh::Client;

async fn list(profile: &std::path::Path) -> anyhow::Result<()> {
    let mesh = Client::new(profile);
    for device in mesh.devices().await? {
        println!("{} {:?}", device.name, device.services);
    }
    Ok(())
}
```

`connect(member, service)` returns the service kind and a Tokio Unix stream. `send(member, path)` waits for file delivery. `tetramote(member)` returns a validated guest URL. Treat that URL as a credential. Prefer full endpoint IDs when saving device choices.

## T3 Code

Start T3 Code on each participating machine. Check that `t3 environment link --help` supports `--from` and `--access`. Enable **Settings → Labs → Linked environments** on versions with that switch.

Run `tetra-mesh enable t3` on the laptop and `tetra-mesh enable t3 --allow laptop` on studio. This lets laptop agents use studio. To grant the reverse direction, run `tetra-mesh allow t3 studio` on the laptop. You can also use `--with-t3` during initial enrollment. When adding T3 later, the upgraded owner must be online to register the T3 environment ID. Check `t3 environment list --json` after the next sync.

`tetra-mesh deny t3 laptop` withdraws incoming agent access on this host. `tetra-mesh disable t3` withdraws managed T3 access including desktop grants and removes managed outgoing links. Leave T3 running for cleanup. Independent pairings stay in place.

## Automatic startup

`init` and `join` install and start the service. If you already enrolled, run these commands after upgrading or to repair startup. Your identity, key and existing links stay in place.

```sh
tetra-mesh up
tetra-mesh service status
```

On macOS, a per-user LaunchAgent starts Mesh at login and restarts it if it exits. After a reboot, sign in to that account. On Linux, Mesh enables a systemd user service and asks logind to enable lingering so it starts at boot and stays up after logout. Lingering applies to all services for that account and remains enabled after uninstall. If your system requires an administrator, run `sudo loginctl enable-linger "$(id -un)"` once, then run `tetra-mesh up` as your regular user.

T3 Code runs separately. Its server must also be running for linked agents to work. Mesh reconnects when T3 Code becomes available.

## Add hosts to Run on

Use T3 Code Desktop on the computer where you want to start threads. Update both machines to a build with `tetra-mesh desktop` and restart their Mesh services after upgrading. Keep T3 Code running on both.

1. On your desktop, run `tetra-mesh desktop enable` once. For a new mesh, use `tetra-mesh init --name laptop --desktop`.
2. On each host you want to use, run `tetra-mesh desktop allow laptop`. Replace `laptop` with your desktop's mesh name. For a new host, combine this with enrollment using `tetra-mesh join --name studio --allow-desktop laptop`.
3. T3 Code opens a confirmation on the desktop. Check the loopback address against `tetra-mesh desktop status` and accept it. Select the host in **Run on** when starting a thread.

Mesh carries the connection over Iroh. You can leave T3 LAN access and T3 Connect off. The desktop needs a graphical login and a registered `t3code://` handler. Each host gets a stable desktop address on `127.0.0.1` in the range 44001–44999. Desktop pairing uses a five-minute single-use credential. Mesh sends the prompt once per grant. If you dismiss it, it expires, or T3 forgets the connection, run `tetra-mesh desktop retry studio` on the desktop. The prompt status indicates delivery to the OS. T3 Code manages the saved connection and the final confirmation.

### If the host is already in Run on

T3 Code protects saved environments against new addresses. If it says the host is already saved, keep the existing entry. Open **Settings → Environments → the host → Routes → Add route**. Use the desktop address shown by `tetra-mesh desktop status` on the laptop. On the host, run `tetra-mesh desktop code laptop` for a fresh five-minute pairing code. Paste the code into the dialog and save the route. Treat the code as a secret.

**Only allow desktops you trust.** A grant lets that member connect to this host's T3 server and request standard desktop credentials, including terminal and file access, independently of the agent access setting. Grants are off by default and bound to the enrolled device ID. A new member cannot inherit a grant by reusing a name. The plain agent link keeps its existing restrictions.

- To withdraw access, run `tetra-mesh desktop deny laptop` on the host. Mesh closes the route and revokes its labeled T3 desktop sessions and pending credentials. Keep Mesh and T3 running during cleanup. Independent LAN, SSH and Connect pairings remain under T3's control.
- To stop automatic prompts and desktop listeners locally, run `tetra-mesh desktop disable`. This keeps the saved entries. Remove unwanted entries from T3 Code's environment settings.

## Manage the mesh

| Command | Effect |
| --- | --- |
| `tetra-mesh status --json` | Show member IDs, T3 environment IDs, loopback ports, route types and link state. |
| `tetra-mesh key` | Print the current enrollment key on the owner. |
| `tetra-mesh rotate` | Replace the owner's key. Enrolled machines stay trusted. |
| `tetra-mesh revoke laptop` | Remove a name or full endpoint ID on the owner, ban that identity and rotate the join key. |
| `tetra-mesh access read-only` | Change the T3 agent access level for authorized members. The mesh replaces affected links. |
| `tetra-mesh up` | Install or repair automatic startup on an enrolled machine. |
| `tetra-mesh service status` | Check service state and startup settings. |
| `tetra-mesh service install` | Register the current binary and profile, and start it. Repeat if the executable moves. |
| `tetra-mesh service start` | Start the installed service. |
| `tetra-mesh service restart` | Reload the installed binary. |
| `tetra-mesh service stop` | Stop the service. |
| `tetra-mesh service uninstall` | Stop and remove the service. Keep local identity and links. |
| `tetra-mesh cleanup` | With the mesh stopped and T3 running, remove managed outgoing links and revoke mesh-issued incoming sessions. |

The T3 agent access default is `approval-required`. Setup accepts `--access read-only`, `approval-required`, `auto-accept-edits`, `auto` or `full-access`. Use full access only when every member should have that authority. Approval-required and automatic modes use T3's orchestration read and operate scopes. Read-only uses orchestration read. Full access requests T3's standard pairing scopes.

To retire a machine, revoke it on the owner, then uninstall its service and run cleanup on that machine. To retire the whole mesh, uninstall and clean up each host. Restarting an enrolled daemon resumes automatic linking. Keep the owner's state backed up securely. Losing it requires creating a new mesh.

## Network and trust

- A key carries the owner's public Iroh endpoint ID and a random 128-bit invitation secret. Every machine generates its own persistent identity. The owner signs versioned membership lists and peers exchange changes over authenticated Iroh connections using `t3-mesh/1`. The current limit is 128 members. Every pair maintains two directional links, so traffic and session counts grow quickly.
- Updates propagate as peers connect. **An offline or partitioned peer can still trust a removed machine until it receives the new list.** Keep the owner online until the remaining machines show the new revision. Revocation cannot cancel work that has already started or remove independently granted T3 access.
- The default uses [Iroh](https://github.com/n0-computer/iroh) discovery and relay services. Use `--relay-only` to disable direct IP paths or `--relay https://your-relay.example` to select your own Iroh relay. Custom relays still use Iroh's default address lookup. The optional `--local-port` mode is for isolated loopback tests only.
- When T3 is enabled, each peer gets a stable agent listener on `127.0.0.1` in the range 43001–43999. Only T3 metadata, linked OAuth, MCP and linked thread read routes pass through. The target supplies its own short-lived pairing code and keeps the real T3 bearer token locally. The calling T3 server receives a random handle bound to that peer. T3 still enforces scopes and access limits.
- Desktop access uses a separate, explicitly authorized connection to the host's local T3 server. Mesh does not publish a T3 Connect host, add mobile push or forward arbitrary destination ports.
- State defaults to `~/.tetra-mesh`. Set `--home` or `TETRA_MESH_HOME` to select a private directory. Identity, enrollment secrets and T3 sessions are stored in owner-only files on disk. Protect these files and backups as credentials. The mesh uses the T3 data root from `--base-dir`, `T3CODE_HOME` or `~/.t3`. Use `--t3` to select another CLI.

## Troubleshooting

The daemon polls peers every five seconds and rechecks T3 links after state changes and about once per minute. Allow time for discovery and pairing. If a join was interrupted, retry with the same name and key. The pending identity is reused.

- **Existing link preserved** means T3 already knows this environment through an independent link. The mesh leaves it alone. To switch deliberately, forget that link in T3 while the mesh is running and wait for the next check.
- **Port in use** means the saved port is occupied. Free it and the daemon will retry. A stable port keeps T3's saved URL valid.
- **Offline** means the remote daemon or Iroh route is unavailable. Check the other machine's service and its network. For T3 errors, check the Labs switch on both hosts and run `t3 environment list --json`.
- On macOS the user LaunchAgent writes to `~/.tetra-mesh/daemon.log`. On Linux use `journalctl --user -u tetra-mesh`. Upgrades may retain the old `~/.t3-mesh` directory and `t3-mesh` service name. A systemd user manager is required for the Linux service. Only one service profile is installed per user. Use foreground mode for additional profiles.

## Verification

```sh
cargo fmt --check
cargo clippy --locked --all-targets -j 2 -- -D warnings
cargo test --locked -j 2
cargo build --locked -j 2
python3 tests/service.py
python3 tests/sharing.py
python3 tests/optional_t3.py
python3 tests/upgrade.py
python3 tests/desktop.py
python3 tests/mesh.py
python3 tests/existing.py
```

The sharing test runs without T3. Set `TETRAMOTE_REPO` to a compatible Tetramote checkout to exercise video, audio, input and disconnects through two daemons. Set `GLASSLY_NATIVE_CLI` to the absolute path of `sdk/cli/src/index.ts` to test native Mesh routes with a simulated phone. Set `GLASSLY_CLI` to the absolute path of `sdk/cli/bin/glassly.js` in a Glassly checkout with dependencies installed to exercise a simulated phone using Bun, a real pairing and a miniapp grant. The Tetramote test captures the OS handoff. The desktop test captures the OS pairing request and verifies it against real T3 servers, including WebSocket access, restart and revocation. The service test uses simulated service managers in a temporary directory. The other Python tests require the T3 CLI. They start separate T3 servers with disposable data roots and loopback-only Iroh endpoints. They exercise pairing, MCP project and thread reads, rotation, restart, access changes, revocation, cleanup and preservation of manual links. For public Iroh discovery use `MESH_NETWORK=default python3 tests/mesh.py`. To require relays use `MESH_NETWORK=relay python3 tests/mesh.py`.

## Publishing an update

Bump the package and lockfile versions. Build the `tetra-mesh` executable with `cargo build --release --locked --bin tetra-mesh` for Apple silicon, Intel Mac, Linux arm64 and Linux x86_64. Name each artifact `tetra-mesh-{macos,linux}-{arm64,x86_64}`. Use `python3 scripts/sign.py RELEASE_DIRECTORY PRIVATE_KEY_PATH` with Python 3.11+ and OpenSSL 3+. The signing key must match `release.pub` and stay outside the repository. Run `python3 tests/update.py RELEASE_DIRECTORY` against the signed files. Publish all four executables and both manifest files together on a stable GitHub release tagged `vX.Y.Z` for the exact source commit.

## License

[MIT](LICENSE) © 2026 Tetramo, Inc.
