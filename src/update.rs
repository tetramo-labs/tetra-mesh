use crate::{Client, service, state::Store};
use anyhow::{Context, Result, bail, ensure};
use clap::Args;
use iroh::{EndpointId, Signature};
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    env,
    fs::{self, File},
    io::{Read, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

const RELEASES: &str = "https://github.com/tetramo-labs/tetra-mesh/releases";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const NAMES: [&str; 2] = ["tetra-mesh", "t3-mesh"];

#[derive(Args)]
pub struct Options {
    #[arg(
        long,
        help = "Verify the release manifest and show available updates without installing"
    )]
    check: bool,
    #[arg(
        long,
        conflicts_with = "check",
        help = "Reinstall the current release as well"
    )]
    force: bool,
    #[arg(long, help = "Leave the running daemon alone until you restart it")]
    no_restart: bool,
    #[arg(
        long,
        value_name = "DIRECTORY",
        help = "Read a signed release from a local directory"
    )]
    from: Option<PathBuf>,
}

#[derive(Deserialize)]
struct Manifest {
    version: String,
    sha256: BTreeMap<String, String>,
}

fn platform() -> Result<String> {
    let arch = match env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x86_64",
        other => bail!("no release for {other}"),
    };
    Ok(format!("tetra-mesh-{}-{arch}", env::consts::OS))
}

impl Options {
    fn read(&self, tag: Option<&Version>, name: &str, limit: u64) -> Result<Vec<u8>> {
        let mut data = Vec::new();
        if let Some(dir) = &self.from {
            File::open(dir.join(name))?
                .take(limit + 1)
                .read_to_end(&mut data)?;
        } else {
            let path = tag
                .map(|v| format!("download/v{v}"))
                .unwrap_or_else(|| "latest/download".to_owned());
            let url = format!("{RELEASES}/{path}/{name}");
            let tmp = tempfile::NamedTempFile::new()?;
            let result = Command::new("curl")
                .args([
                    "-q",
                    "-fsSL",
                    "--proto",
                    "=https",
                    "--proto-redir",
                    "=https",
                    "--connect-timeout",
                    "10",
                    "--max-time",
                    "120",
                    "--retry",
                    "2",
                    "--max-filesize",
                    &limit.to_string(),
                    "--output",
                ])
                .arg(tmp.path())
                .arg(&url)
                .status()
                .context("install curl to download releases")?;
            ensure!(result.success(), "could not download {name} from GitHub");
            tmp.reopen()?.take(limit + 1).read_to_end(&mut data)?;
        }
        ensure!(data.len() as u64 <= limit, "oversized release file");
        Ok(data)
    }
}

fn verify(data: &[u8], signature: &[u8], key: EndpointId) -> Result<Manifest> {
    let bytes = signature
        .try_into()
        .context("invalid release signature length")?;
    key.verify(data, &Signature::from_bytes(&bytes))
        .context("invalid release signature")?;
    Ok(serde_json::from_slice(data)?)
}

fn stable_version(manifest: &Manifest, current: &Version) -> Result<Version> {
    let next = Version::parse(&manifest.version)?;
    ensure!(
        next.pre.is_empty() && next.build.is_empty(),
        "expected a stable release"
    );
    ensure!(
        &next >= current,
        "refusing downgrade from {current} to {next}"
    );
    Ok(next)
}

fn check_binary(data: &[u8], expected: &str) -> Result<()> {
    ensure!(
        data_encoding::HEXLOWER.encode(&Sha256::digest(data)) == expected,
        "release checksum mismatch"
    );
    Ok(())
}

fn stage(dir: &Path, data: &[u8], next: &Version) -> Result<tempfile::TempDir> {
    let tmp = tempfile::Builder::new()
        .prefix(".tetra-update-")
        .tempdir_in(dir)?;
    for name in NAMES {
        let dest = dir.join(name);
        if let Ok(meta) = fs::symlink_metadata(&dest) {
            ensure!(
                meta.is_file() && meta.uid() == nix::unistd::geteuid().as_raw(),
                "{} must be a regular file owned by this user",
                dest.display()
            );
            fs::hard_link(&dest, tmp.path().join(format!("{name}.previous")))?;
        }
        let new = tmp.path().join(name);
        {
            let mut file = File::create_new(&new)?;
            file.write_all(data)?;
            file.set_permissions(fs::Permissions::from_mode(0o755))?;
            file.sync_all()?;
        }
        let output = Command::new(new).arg("--version").output()?;
        ensure!(
            output.status.success()
                && String::from_utf8(output.stdout)?.trim() == format!("tetra-mesh {next}"),
            "replacement executable failed its version check"
        );
    }
    Ok(tmp)
}

fn restore(dir: &Path, stage: &Path, names: &[&str]) -> Result<()> {
    for name in names.iter().rev() {
        let old = stage.join(format!("{name}.previous"));
        let dest = dir.join(name);
        if old.try_exists()? {
            fs::rename(old, dest)?
        } else {
            fs::remove_file(dest)?
        }
    }
    Ok(())
}

async fn restart(store: &Store, expected: &Version, previous: Option<u32>) -> Result<()> {
    service::manage(store, service::Action::Restart)?;
    let client = Client::new(&store.0);
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if let Ok(info) = client.info().await
                && Some(info.pid) != previous
                && info.version == expected.to_string()
                && Some(info.pid) == service::managed_pid(store)?
            {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .context("new daemon did not answer")?
}

pub async fn run(store: &Store, options: Options) -> Result<()> {
    let asset = platform()?;
    let manifest = verify(
        &options.read(None, "manifest.json", 65536)?,
        &options.read(None, "manifest.sig", 64)?,
        include_str!("../release.pub").trim().parse()?,
    )?;
    let current = Version::parse(VERSION)?;
    let next = stable_version(&manifest, &current)?;
    let hash = manifest
        .sha256
        .get(&asset)
        .context("release lacks a binary for this platform")?;
    if next == current && !options.force {
        println!("Tetra Mesh {current} is up to date");
        return Ok(());
    }
    if options.check {
        println!("Tetra Mesh {current} → {next} available");
        return Ok(());
    }
    let exe = env::current_exe()?.canonicalize()?;
    let dir = exe.parent().context("missing binary directory")?;
    ensure!(
        NAMES.iter().any(|name| exe == dir.join(name)),
        "run the installed tetra-mesh or t3-mesh binary"
    );
    let lock = File::open(dir)?;
    lock.try_lock().context("another update is active")?;
    let running = store.lock("daemon.lock")?.try_lock().is_err();
    let managed = running && !options.no_restart;
    let previous = if managed {
        let info = Client::new(&store.0)
            .info()
            .await
            .context("cannot identify active daemon, stop it or use --no-restart")?;
        ensure!(
            Some(info.pid) == service::managed_pid(store)?
                && info.executable.canonicalize()?.parent() == Some(dir),
            "different or foreground daemon running, use --no-restart"
        );
        Some(info.pid)
    } else {
        None
    };
    let data = options.read(Some(&next), &asset, 96 * 1024 * 1024)?;
    check_binary(&data, hash)?;
    let tmp = stage(dir, &data, &next)?;
    let mut installed = Vec::new();
    let result: Result<()> = async {
        for name in NAMES {
            fs::rename(tmp.path().join(name), dir.join(name))?;
            installed.push(name);
        }
        if managed {
            restart(store, &next, previous).await?
        }
        Ok(())
    }
    .await;
    if let Err(error) = result {
        if let Err(rollback) = restore(dir, tmp.path(), &installed) {
            bail!(
                "{error:#}. Rollback failed: {rollback}. Backups: {}",
                tmp.keep().display()
            )
        }
        if managed && installed.len() == NAMES.len() {
            restart(store,&current,None).await.with_context(||format!("{error:#}. Previous binaries restored but the previous daemon failed to restart"))?;
        }
        bail!("update failed, previous installation restored: {error:#}");
    }
    println!("Installed Tetra Mesh {next} in {}", dir.display());
    if running && !managed {
        println!("Restart the daemon to use the update")
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::SecretKey;

    #[test]
    fn verifies_signer_and_exact_manifest() {
        let key = SecretKey::generate();
        let release = br#"{"version":"1.2.3","sha256":{}}"#;
        let sig = key.sign(release).to_bytes();
        assert!(verify(release, &sig, key.public()).is_ok());
        assert!(verify(release, &sig, SecretKey::generate().public()).is_err());
        assert!(verify(b"{}", &sig, key.public()).is_err());
        assert!(verify(release, &sig[..63], key.public()).is_err());
    }

    #[test]
    fn stable_versions_and_hashes_only() {
        let now = Version::new(1, 2, 9);
        for (v, ok) in [
            ("1.2.10", true),
            ("1.2.9", true),
            ("1.2.8", false),
            ("2.0.0-beta", false),
            ("../next", false),
        ] {
            let manifest = Manifest {
                version: v.into(),
                sha256: Default::default(),
            };
            assert_eq!(stable_version(&manifest, &now).is_ok(), ok);
        }
        let digest = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert!(check_binary(b"abc", digest).is_ok());
        assert!(check_binary(b"abcd", digest).is_err());
    }
}
