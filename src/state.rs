use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use clap::ValueEnum;
use iroh::{EndpointId, SecretKey, Signature};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::Write,
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};
use subtle::ConstantTimeEq;

pub type Id = EndpointId;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum AccessMode {
    ReadOnly,
    ApprovalRequired,
    AutoAcceptEdits,
    Auto,
    FullAccess,
}

impl AccessMode {
    pub fn flag(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::ApprovalRequired => "approval-required",
            Self::AutoAcceptEdits => "auto-accept-edits",
            Self::Auto => "auto",
            Self::FullAccess => "full-access",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Member {
    pub name: String,
    pub environment: String,
    pub local_port: Option<u16>,
}

impl Member {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.name.trim().is_empty()
                && self.name.len() <= 80
                && !self.name.chars().any(char::is_control),
            "use a printable name of 1–80 bytes"
        );
        ensure!(
            self.environment.is_empty()
                || self.environment.len() == 36
                    && self
                        .environment
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() || b == b'-'),
            "invalid T3 environment ID"
        );
        ensure!(self.local_port != Some(0), "use a nonzero local port");
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Roster {
    pub revision: u64,
    pub members: BTreeMap<Id, Member>,
    pub banned: BTreeSet<Id>,
    signature: String,
}

impl Roster {
    fn payload(&self) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(&(
            "t3-mesh/1 roster",
            self.revision,
            &self.members,
            &self.banned,
        ))?)
    }
    fn sign(&mut self, key: &SecretKey) -> Result<()> {
        self.revision += 1;
        self.signature = B64.encode(key.sign(&self.payload()?).to_bytes());
        Ok(())
    }
    pub fn verify(&self, root: Id) -> Result<()> {
        let sig = B64
            .decode(&self.signature)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("invalid roster signature length"))?;
        root.verify(&self.payload()?, &Signature::from_bytes(&sig))
            .context("invalid roster signature")?;
        ensure!(self.members.contains_key(&root), "missing mesh owner");
        Ok(())
    }
}

pub struct Invite {
    pub root: Id,
    pub secret: [u8; 16],
    pub port: Option<u16>,
}

impl Invite {
    pub fn encode(&self) -> String {
        let mut bytes = self.root.as_bytes().to_vec();
        bytes.extend(self.secret);
        if let Some(port) = self.port {
            bytes.extend(port.to_be_bytes())
        }
        format!("t3m_{}", B64.encode(bytes))
    }
    pub fn parse(s: &str) -> Result<Self> {
        let bytes = B64
            .decode(
                s.trim()
                    .strip_prefix("t3m_")
                    .context("expected a t3m_ key")?,
            )
            .context("invalid key encoding")?;
        ensure!(matches!(bytes.len(), 48 | 50), "invalid mesh key length");
        Ok(Self {
            root: Id::from_bytes(bytes[..32].try_into()?)?,
            secret: bytes[32..48].try_into()?,
            port: (bytes.len() == 50).then(|| u16::from_be_bytes([bytes[48], bytes[49]])),
        })
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct State {
    pub key: [u8; 32],
    pub root: Id,
    pub invite: Option<[u8; 16]>,
    pub roster: Roster,
    pub access: AccessMode,
    pub t3: PathBuf,
    pub base: PathBuf,
    pub relay: Option<String>,
    #[serde(default)]
    pub relay_only: bool,
    #[serde(default)]
    pub desktop: crate::desktop::Config,
    #[serde(default = "legacy_t3")]
    pub t3_enabled: bool,
    #[serde(default)]
    pub t3_grants: Option<BTreeSet<Id>>,
    #[serde(default)]
    pub services: BTreeMap<String, crate::sharing::Service>,
}

pub fn legacy_t3() -> bool {
    true
}
impl State {
    pub fn resolve(&self, member: &str) -> Result<Id> {
        if member.len() == 64 && member.bytes().all(|c| c.is_ascii_hexdigit()) {
            let id: Id = member.parse()?;
            ensure!(
                id != self.id() && self.roster.members.contains_key(&id),
                "unknown peer ID"
            );
            return Ok(id);
        }
        let mut matches = self
            .roster
            .members
            .iter()
            .filter(|(_, m)| m.name.eq_ignore_ascii_case(member));
        let (&id, _) = matches
            .next()
            .context("unknown member, check tetra-mesh status")?;
        ensure!(
            matches.next().is_none() && id != self.id(),
            "select another member by unique name or endpoint ID"
        );
        Ok(id)
    }
    pub fn t3_allowed(&self, id: Id) -> bool {
        self.t3_enabled
            && self
                .t3_grants
                .as_ref()
                .is_none_or(|grants| grants.contains(&id))
    }
    pub fn register_t3(&mut self, id: Id, env: String) -> Result<()> {
        self.invitation()?;
        ensure!(!env.is_empty(), "missing environment ID");
        ensure!(
            !self
                .roster
                .members
                .iter()
                .any(|(other, m)| *other != id && m.environment == env),
            "T3 environment already enrolled"
        );
        let m = self.roster.members.get_mut(&id).context("not a member")?;
        if m.environment == env {
            return Ok(());
        }
        ensure!(m.environment.is_empty(), "T3 environment changed");
        m.environment = env;
        m.validate()?;
        self.roster.sign(&self.identity())
    }

    pub fn new(
        key: SecretKey,
        member: Member,
        access: AccessMode,
        t3: PathBuf,
        base: PathBuf,
        relay: Option<String>,
    ) -> Result<Self> {
        member.validate()?;
        let root = key.public();
        let mut roster = Roster {
            revision: 0,
            members: BTreeMap::from([(root, member)]),
            banned: BTreeSet::new(),
            signature: String::new(),
        };
        roster.sign(&key)?;
        Ok(Self {
            key: key.to_bytes(),
            root,
            invite: Some(rand::random()),
            roster,
            access,
            t3,
            base,
            relay,
            relay_only: false,
            desktop: Default::default(),
            t3_enabled: true,
            t3_grants: None,
            services: Default::default(),
        })
    }
    pub fn identity(&self) -> SecretKey {
        SecretKey::from_bytes(&self.key)
    }
    pub fn id(&self) -> Id {
        self.identity().public()
    }
    pub fn invitation(&self) -> Result<Invite> {
        ensure!(self.id() == self.root, "run this on the mesh owner");
        Ok(Invite {
            root: self.root,
            secret: self.invite.context("no invite key")?,
            port: self.roster.members[&self.root].local_port,
        })
    }
    pub fn admit(&mut self, id: Id, member: Member, secret: [u8; 16]) -> Result<()> {
        let invite = self.invitation()?;
        ensure!(
            bool::from(invite.secret.ct_eq(&secret)) && !self.roster.banned.contains(&id),
            "key rejected or device revoked"
        );
        member.validate()?;
        ensure!(
            member.local_port.is_some() == invite.port.is_some(),
            "network mode mismatch"
        );
        if let Some(existing) = self.roster.members.get(&id) {
            ensure!(existing == &member, "different registration for this ID");
            return Ok(());
        }
        ensure!(self.roster.members.len() < 128, "mesh is full");
        for other in self.roster.members.values() {
            ensure!(
                !other.name.eq_ignore_ascii_case(&member.name),
                "name already taken, use --name"
            );
            ensure!(
                member.environment.is_empty() || other.environment != member.environment,
                "T3 environment already enrolled"
            );
        }
        self.roster.members.insert(id, member);
        self.roster.sign(&self.identity())
    }
    pub fn revoke(&mut self, selector: &str) -> Result<()> {
        self.invitation()?;
        let matches: Vec<_> = self
            .roster
            .members
            .iter()
            .filter(|(id, m)| m.name == selector || id.to_string() == selector)
            .map(|(id, _)| *id)
            .collect();
        let [id] = matches.as_slice() else {
            bail!("use a unique member name or full endpoint ID")
        };
        ensure!(*id != self.root, "cannot revoke the mesh owner");
        self.roster.members.remove(id);
        self.roster.banned.insert(*id);
        self.invite = Some(rand::random());
        self.roster.sign(&self.identity())
    }
}

#[derive(Clone)]
pub struct Store(pub PathBuf);

impl Store {
    pub fn open(path: PathBuf) -> Result<Self> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&path)?;
        let meta = path.symlink_metadata()?;
        ensure!(
            meta.is_dir()
                && meta.uid() == nix::unistd::geteuid().as_raw()
                && meta.permissions().mode() & 0o077 == 0,
            "{} must be a private directory you own (mode 700)",
            path.display()
        );
        Ok(Self(path.canonicalize()?))
    }
    pub fn lock(&self, name: &str) -> Result<File> {
        Ok(File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.0.join(name))?)
    }
    pub fn read<T: DeserializeOwned>(&self, name: &str) -> Result<T> {
        let path = self.0.join(name);
        Ok(serde_json::from_reader(File::open(&path).with_context(
            || format!("cannot open {}", path.display()),
        )?)?)
    }
    pub fn optional<T: DeserializeOwned + Default>(&self, name: &str) -> Result<T> {
        if !self.0.join(name).try_exists()? {
            return Ok(T::default());
        }
        self.read(name)
    }
    pub fn write(&self, name: &str, value: &impl Serialize) -> Result<()> {
        atomic(&self.0.join(name), &serde_json::to_vec_pretty(value)?)
    }
    pub fn state(&self) -> Result<State> {
        self.read("state.json")
            .context("cannot load mesh, run init or join first")
    }
    pub fn update<T>(&self, f: impl FnOnce(&mut State) -> Result<T>) -> Result<T> {
        let lock = self.lock("state.lock")?;
        lock.lock()?;
        let mut state = self.state()?;
        let result = f(&mut state)?;
        self.write("state.json", &state)?;
        Ok(result)
    }
    pub fn merge(&self, roster: Roster) -> Result<()> {
        let state = self.state()?;
        if roster.revision <= state.roster.revision {
            return Ok(());
        }
        roster.verify(state.root)?;
        self.update(|s| {
            if roster.revision > s.roster.revision {
                s.roster = roster
            }
            Ok(())
        })
    }
}

pub fn atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent().context("no parent")?)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn machine(name: &str, n: u32) -> Member {
        Member {
            name: name.into(),
            environment: format!("be039be0-626b-48d9-8481-{n:012x}"),
            local_port: None,
        }
    }

    fn owner() -> State {
        State::new(
            SecretKey::generate(),
            machine("owner", 1),
            AccessMode::ApprovalRequired,
            "t3".into(),
            "data".into(),
            None,
        )
        .unwrap()
    }

    #[test]
    fn invitation_has_only_public_id_and_enrollment_secret() {
        let state = owner();
        let invite = state.invitation().unwrap();
        let raw = invite.encode();
        assert_eq!(raw.len(), 68);
        let parsed = Invite::parse(&format!(" {raw}\n")).unwrap();
        assert_eq!(parsed.root, state.id());
        assert_eq!(parsed.secret, state.invite.unwrap());
        assert_eq!(parsed.port, None);
        assert!(Invite::parse(&raw[1..]).is_err());
        assert!(Invite::parse("t3m_Zm9v").is_err());
        assert!(Invite::parse("t3m_!").is_err());
    }

    #[test]
    fn signed_rosters_cannot_be_changed_or_replayed() {
        let mut state = owner();
        let tmp = tempdir().unwrap();
        let store = Store::open(tmp.path().join("mesh")).unwrap();
        store.write("state.json", &state).unwrap();
        let old = state.roster.clone();
        let id = SecretKey::generate().public();
        state
            .admit(id, machine("bravo", 2), state.invite.unwrap())
            .unwrap();
        let mut forged = state.roster.clone();
        forged.members.get_mut(&id).unwrap().name = "renamed".into();
        assert!(store.merge(forged).is_err());
        assert!(state.roster.verify(SecretKey::generate().public()).is_err());
        store.merge(state.roster.clone()).unwrap();
        store.merge(old).unwrap();
        assert_eq!(store.state().unwrap().roster.members[&id].name, "bravo");
        assert_eq!(
            store
                .0
                .join("state.json")
                .metadata()
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    #[test]
    fn enrollment_is_idempotent_and_rejects_conflicts() {
        let mut state = owner();
        let secret = state.invite.unwrap();
        let id = SecretKey::generate().public();
        let other = SecretKey::generate().public();
        let mut wrong = secret;
        wrong[0] ^= 1;
        assert!(state.admit(id, machine("bravo", 2), wrong).is_err());
        state.admit(id, machine("bravo", 2), secret).unwrap();
        state.admit(id, machine("bravo", 2), secret).unwrap();
        assert!(state.admit(other, machine("BRAVO", 3), secret).is_err());
        assert!(state.admit(other, machine("charlie", 2), secret).is_err());
        assert!(state.admit(other, machine("charlie\n", 3), secret).is_err());
        assert_eq!(state.roster.revision, 2);
    }

    #[test]
    fn a_device_name_cannot_take_over_an_endpoint_id() {
        let mut state = owner();
        let id = SecretKey::generate().public();
        let other = SecretKey::generate().public();
        state
            .admit(other, machine(&id.to_string(), 2), state.invite.unwrap())
            .unwrap();
        assert!(state.resolve(&id.to_string()).is_err());
        state
            .admit(id, machine("bravo", 3), state.invite.unwrap())
            .unwrap();
        assert_eq!(state.resolve(&id.to_string()).unwrap(), id);
    }

    #[test]
    fn removal_bans_identity_and_rotates_secret() {
        let mut state = owner();
        let secret = state.invite.unwrap();
        let key = SecretKey::generate();
        state
            .admit(key.public(), machine("bravo", 2), secret)
            .unwrap();
        let mut peer = state.clone();
        peer.key = key.to_bytes();
        peer.invite = None;
        assert!(peer.revoke("owner").is_err());
        assert!(peer.invitation().is_err());
        assert!(state.revoke("owner").is_err());
        state.revoke("bravo").unwrap();
        assert!(
            state
                .admit(key.public(), machine("bravo", 2), state.invite.unwrap())
                .is_err()
        );
        assert!(
            state
                .admit(SecretKey::generate().public(), machine("bravo", 2), secret)
                .is_err()
        );
        assert_eq!(state.roster.members.len(), 1);
        state.roster.verify(state.root).unwrap();
    }

    #[test]
    fn public_directory_is_rejected() {
        let tmp = tempdir().unwrap();
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(Store::open(tmp.path().to_owned()).is_err());
    }
}
