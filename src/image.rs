pub(crate) mod accounts;
mod adopt;
mod builds;
mod catalogs;
pub(crate) mod diff;
pub(crate) mod history;
pub(crate) mod lock;
pub(crate) mod publishers;
mod release;
pub(crate) mod root;

pub(crate) use adopt::adopt_image;
pub(crate) use release::ReleaseIdentity;

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, DirBuilder, File, OpenOptions},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use rusqlite::{Connection, OptionalExtension, params};
use rustix::{
    fs::{AtFlags, FileType, FlockOperation, RenameFlags, flock, renameat_with, statat},
    io::Errno,
    process::{getegid, geteuid},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use self::root::{Fingerprint, Observation, Root, StateOwner};
use crate::{
    attestation::BuildTrust,
    file_caps::FileCapabilities,
    kdl_format::{ImageDefinition, PublisherConfig, read_image_definition},
    model::{
        ImagePolicy, Node, Ownership, PackageFacets, Selection, Track, validate_digest,
        validate_name, validate_publisher,
    },
    repo::{
        BuildReceipt, CatalogCheckpoint, Published, canonical_repo, catalog_index, read_trust_root,
    },
};

pub(crate) const IMAGE_FORMAT: u32 = 1;
// Development databases also used format 1 but did not set an application ID.
const IMAGE_APPLICATION_ID: i32 = i32::from_be_bytes(*b"CPSI");
/// The version of the image database's tables, in SQLite's `user_version`.
/// Pre-release schema v2 stores native `paths` columns and Zstandard-compressed
/// installed manifests; pre-release v1 databases are rejected rather than migrated.
const IMAGE_SCHEMA_VERSION: i32 = 2;
/// The image state: the package database, transaction staging, prepared
/// kernels and vendor configuration proposals. It is a directory of the root
/// filesystem, so each Btrfs boot environment snapshot carries the state that
/// matches its files. `/var` can be a mount shared by every environment, and
/// `/usr` holds only what packages and triggers put there.
pub(crate) const STATE_DIRECTORY: &str = ".cps";
/// Marks an unfinished adoption of the image by root.
const ADOPTING: &str = "adopting";

/// The files in the image state that control it: the lock, the database,
/// and the rollback journal and WAL files SQLite may keep beside it.
const STATE_FILES: &[&str] = &[
    "lock",
    "state.sqlite",
    "state.sqlite-journal",
    "state.sqlite-wal",
    "state.sqlite-shm",
];
pub(crate) const CONFIG_UPDATES_DIRECTORY: &str = ".cps/config-updates";
/// The mount point of `/var`. Packages never ship anything at or below it.
/// An image starts with it as an empty directory, and tmpfiles.d and
/// sysusers.d populate `/var` at boot or during a live transaction.
pub(crate) const VAR_DIRECTORY: &str = "var";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProfileIntent {
    pub(crate) roots: BTreeSet<String>,
    pub(crate) local: BTreeSet<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DormantConfig {
    pub publisher: String,
    pub identity: String,
    pub vendor: Node,
    pub local: Option<Node>,
    pub pending_revision: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub retained: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Settings {
    pub format: u32,
    pub id: String,
    pub revision: u64,
    #[serde(default, skip_serializing_if = "publisher_generation_is_initial")]
    pub publisher_generation: u64,
    pub arch: String,
    pub facets: BTreeMap<String, bool>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub package_facets: PackageFacets,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) mediators: BTreeMap<String, String>,
    /// The user and group that own the image state. A user other than root
    /// owns every file of its image; see [`Settings::ownership`]. An opened
    /// image takes them from the state directory, which must belong to the
    /// user running CPS.
    pub uid: u32,
    pub gid: u32,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(crate) created_directories: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_parent: Option<BootParent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) boot_revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) bootstrap_catalog: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) catalog_checkpoints: BTreeMap<String, CatalogCheckpoint>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) profile_packages: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) profile_intent: Option<ProfileIntent>,
    /// The signed release whose composition `profile_packages` holds.
    /// Images that applied their profile before CPS recorded it have none
    /// until the next profile update.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) release: Option<ReleaseIdentity>,
    pub(crate) config_updates: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) dormant_configs: BTreeMap<String, DormantConfig>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) freezes: BTreeMap<String, crate::plan::FrozenPackage>,
}

pub(crate) fn publisher_generation_is_initial(generation: &u64) -> bool {
    *generation == 0
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct BootParent {
    pub id: String,
    pub revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_revision: Option<u64>,
}

impl BootParent {
    pub(crate) fn image_revision(&self) -> u64 {
        self.source_revision.unwrap_or(self.revision)
    }
}

impl Settings {
    pub(crate) fn check_state_paths(&self, paths: &BTreeMap<String, Managed>) -> Result<()> {
        let directory = STATE_DIRECTORY;
        let prefix = format!("{directory}/");
        ensure!(
            !paths.contains_key(directory)
                && !paths
                    .range(prefix.clone()..)
                    .next()
                    .is_some_and(|(path, _)| path.starts_with(&prefix)),
            "reserved image state path {directory}"
        );
        Ok(())
    }

    pub(crate) fn boot_revision(&self) -> u64 {
        self.boot_revision.unwrap_or(self.revision)
    }

    /// The `boot_revision` to record when a live change moves this root to
    /// `revision`. A change that keeps the revision keeps the record too.
    pub(crate) fn boot_revision_after(&self, revision: u64) -> Option<u64> {
        if revision == self.revision {
            self.boot_revision
        } else {
            Some(self.boot_revision())
        }
    }

    pub(crate) fn as_boot_parent(&self) -> BootParent {
        BootParent {
            id: self.id.clone(),
            revision: self.boot_revision(),
            source_revision: self.boot_revision.map(|_| self.revision),
        }
    }

    /// The facet policy that selects package actions.
    pub(crate) fn selection(&self) -> Selection<'_> {
        Selection {
            arch: &self.arch,
            facets: &self.facets,
            packages: &self.package_facets,
        }
    }

    pub(crate) fn policy(&self) -> ImagePolicy {
        ImagePolicy {
            facets: self.facets.clone(),
            package_facets: self.package_facets.clone(),
        }
    }

    pub(crate) fn set_policy(&mut self, policy: ImagePolicy) {
        self.facets = policy.facets;
        self.package_facets = policy.package_facets;
    }

    pub(crate) fn next_revision(&self) -> Result<u64> {
        self.revision
            .checked_add(1)
            .context("image revision exhausted")
    }

    pub(crate) fn check_profile_packages(
        &self,
        installed: &BTreeMap<String, Installed>,
    ) -> Result<()> {
        for (name, digest) in &self.profile_packages {
            validate_digest(digest).context("invalid signed profile manifest digest")?;
            ensure!(
                installed
                    .get(name)
                    .is_some_and(|package| &package.published.sha256 == digest),
                "{name} is protected by the installed signed profile; apply a signed profile update to change it"
            );
        }
        Ok(())
    }

    pub(crate) fn check_catalog(
        &self,
        publisher: &Publisher,
        next: &CatalogCheckpoint,
    ) -> Result<()> {
        next.check_follows(
            self.catalog_checkpoints.get(&publisher.name),
            &publisher.track,
        )
        .with_context(|| {
            format!(
                "checking installed catalog checkpoint for {}",
                publisher.name
            )
        })
    }

    pub(crate) fn check_profile_intent(
        &self,
        installed: &BTreeMap<String, Installed>,
    ) -> Result<()> {
        ensure!(
            self.profile_packages.is_empty() == self.profile_intent.is_none(),
            "installed signed profiles require recorded package roots"
        );
        if let Some(intent) = &self.profile_intent {
            ensure!(
                !intent.roots.is_empty()
                    && intent
                        .roots
                        .iter()
                        .all(|name| self.profile_packages.contains_key(name))
                    && intent.local.iter().all(|name| installed.contains_key(name))
                    && installed.iter().all(|(name, package)| {
                        package.explicit
                            == (intent.roots.contains(name) || intent.local.contains(name))
                    }),
                "installed package marks differ from the recorded profile and local roots"
            );
        }
        Ok(())
    }

    /// Whether files get the owners their manifests name. CPS cannot
    /// change the owner of a file it writes without root privileges, so an
    /// unprivileged user's image owns every file as that user.
    pub(crate) fn ownership(&self) -> Ownership {
        if self.uid == 0 {
            Ownership::Named
        } else {
            Ownership::Creator
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Publisher {
    pub name: String,
    pub repo: PathBuf,
    pub key: Vec<u8>,
    /// The release track this image follows; its catalogs must carry it.
    #[serde(default, skip_serializing_if = "Track::is_rolling")]
    pub(crate) track: Track,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) build_trust: Option<BuildTrust>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(untagged)]
pub(crate) enum Publishers {
    Single(Publisher),
    Ordered(Vec<Publisher>),
    Profiled {
        release_profile: String,
        publishers: Vec<Publisher>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signed_count: Option<usize>,
    },
}

impl Publishers {
    fn new(publishers: Vec<Publisher>, profile: Option<String>) -> Result<Self> {
        let publishers = match profile {
            Some(release_profile) => Self::Profiled {
                release_profile,
                publishers,
                signed_count: None,
            },
            None => match <[Publisher; 1]>::try_from(publishers) {
                Ok([publisher]) => Self::Single(publisher),
                Err(publishers) => Self::Ordered(publishers),
            },
        };
        publishers.validate()?;
        Ok(publishers)
    }

    pub(crate) fn as_slice(&self) -> &[Publisher] {
        match self {
            Self::Single(publisher) => std::slice::from_ref(publisher),
            Self::Ordered(publishers) => publishers,
            Self::Profiled { publishers, .. } => publishers,
        }
    }

    fn as_mut_slice(&mut self) -> &mut [Publisher] {
        match self {
            Self::Single(publisher) => std::slice::from_mut(publisher),
            Self::Ordered(publishers) => publishers,
            Self::Profiled { publishers, .. } => publishers,
        }
    }

    /// Advance each publisher's pinned trust root through the trust history
    /// of the catalog the image now applies.
    pub(crate) fn advance_pins(
        &mut self,
        checkpoints: &BTreeMap<String, CatalogCheckpoint>,
    ) -> Result<()> {
        for publisher in self.as_mut_slice() {
            if let Some(point) = checkpoints.get(&publisher.name) {
                publisher.key = point
                    .advance_pin(&publisher.key)
                    .with_context(|| format!("advancing the trust root of {}", publisher.name))?;
            }
        }
        Ok(())
    }

    /// Whether `next` is these publishers, with each pinned trust root
    /// unchanged or advanced along its history.
    pub(crate) fn advanced_to(&self, next: &Self) -> bool {
        let mut unadvanced = next.clone();
        for (publisher, current) in unadvanced.as_mut_slice().iter_mut().zip(self.as_slice()) {
            if crate::repo::check_trust_pin_advanced(&current.key, &publisher.key).is_err() {
                return false;
            }
            publisher.key.clone_from(&current.key);
        }
        unadvanced == *self
    }

    pub(crate) fn release_profile(&self) -> Option<&str> {
        match self {
            Self::Profiled {
                release_profile, ..
            } => Some(release_profile),
            _ => None,
        }
    }

    pub(crate) fn signed_publishers(&self) -> &[Publisher] {
        match self {
            Self::Profiled {
                publishers,
                signed_count,
                ..
            } => &publishers[..signed_count.unwrap_or(publishers.len())],
            _ => &[],
        }
    }

    pub(crate) fn is_local(&self, name: &str) -> bool {
        self.release_profile().is_some()
            && self.as_slice()[self.signed_publishers().len()..]
                .iter()
                .any(|publisher| publisher.name == name)
    }

    fn with_publishers(&self, publishers: Vec<Publisher>) -> Result<Self> {
        let Some(profile) = self.release_profile() else {
            return Self::new(publishers, None);
        };
        let count = self.signed_publishers().len();
        let result = Self::Profiled {
            release_profile: profile.to_owned(),
            signed_count: (count != publishers.len()).then_some(count),
            publishers,
        };
        result.validate()?;
        Ok(result)
    }

    pub(crate) fn get(&self, name: &str) -> Option<&Publisher> {
        self.as_slice()
            .iter()
            .find(|publisher| publisher.name == name)
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            !self.as_slice().is_empty(),
            "an image requires at least one publisher"
        );
        if let Some(profile) = self.release_profile() {
            validate_name(profile).context("invalid image release profile")?;
        }
        if let Self::Profiled {
            signed_count: Some(count),
            publishers,
            ..
        } = self
        {
            ensure!(
                *count > 0 && *count < publishers.len(),
                "invalid signed publisher count"
            );
        }
        let mut names = BTreeSet::new();
        for publisher in self.as_slice() {
            validate_publisher(&publisher.name)?;
            if let Some(trust) = &publisher.build_trust {
                trust.validate()?;
                trust.check_publisher_trust(&publisher.key)?;
            }
            ensure!(
                names.insert(&publisher.name),
                "duplicate publisher {}",
                publisher.name
            );
        }
        Ok(())
    }
}

impl Publisher {
    fn from_config(name: &str, repo: &Path, key: &Path) -> Result<Self> {
        validate_publisher(name)?;
        Ok(Self {
            name: name.to_owned(),
            repo: canonical_repo(repo)?,
            key: read_trust_root(key)?,
            track: Track::default(),
            build_trust: None,
        })
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Installed {
    pub published: Published,
    pub explicit: bool,
}

impl Installed {
    pub(crate) fn verify(&self, name: &str, publishers: &Publishers) -> Result<()> {
        let manifest = &self.published.manifest;
        ensure!(
            manifest.name == name && publishers.get(&manifest.publisher).is_some(),
            "invalid installed package identity for {name}"
        );
        self.published.verify()
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Managed {
    pub node: Node,
    pub owners: BTreeSet<String>,
    pub preserve: bool,
    pub implicit: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) original_name: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct State {
    pub settings: Settings,
    #[serde(rename = "publisher")]
    pub(crate) publishers: Publishers,
    pub installed: BTreeMap<String, Installed>,
    pub paths: BTreeMap<String, Managed>,
}

/// A next state recorded as changes to the committed state it replaces.
///
/// A pending transaction always applies to the committed revision it was
/// planned against: the committed tables cannot change while it is pending.
/// A transaction changes publishers only by advancing their pinned trust
/// roots, and the delta records them only then.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StateDelta {
    pub settings: Settings,
    /// New or changed packages, or `null` for removed packages.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) installed: BTreeMap<String, Option<Installed>>,
    /// New or changed managed paths, or `null` for removed paths.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) paths: BTreeMap<String, Option<Managed>>,
    /// The publishers with their advanced trust pins, when any advanced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) publishers: Option<Publishers>,
}

fn changes<T: Clone + PartialEq>(
    before: &BTreeMap<String, T>,
    after: &BTreeMap<String, T>,
) -> BTreeMap<String, Option<T>> {
    let mut changes = BTreeMap::new();
    for (key, value) in after {
        if before.get(key) != Some(value) {
            changes.insert(key.clone(), Some(value.clone()));
        }
    }
    for key in before.keys() {
        if !after.contains_key(key) {
            changes.insert(key.clone(), None);
        }
    }
    changes
}

fn apply_changes<T: Clone + PartialEq>(
    base: &mut BTreeMap<String, T>,
    changes: &BTreeMap<String, Option<T>>,
    kind: &str,
) -> Result<()> {
    for (key, change) in changes {
        match change {
            Some(value) => ensure!(
                base.insert(key.clone(), value.clone()).as_ref() != Some(value),
                "pending {kind} change for {key} does not change the committed state"
            ),
            None => ensure!(
                base.remove(key).is_some(),
                "pending {kind} removal of {key} is absent from the committed state"
            ),
        }
    }
    Ok(())
}

impl StateDelta {
    pub(crate) fn between(base: &State, next: &State) -> Self {
        Self {
            settings: next.settings.clone(),
            installed: changes(&base.installed, &next.installed),
            paths: changes(&base.paths, &next.paths),
            publishers: (next.publishers != base.publishers).then(|| next.publishers.clone()),
        }
    }

    /// Rebuild the full next state on top of the committed state.
    pub(crate) fn apply(&self, base: &State) -> Result<State> {
        let mut next = base.clone();
        next.settings = self.settings.clone();
        apply_changes(&mut next.installed, &self.installed, "package")?;
        apply_changes(&mut next.paths, &self.paths, "path")?;
        if let Some(publishers) = &self.publishers {
            ensure!(
                base.publishers.advanced_to(publishers),
                "the pending transaction changes publishers other than by advancing their trust roots"
            );
            next.publishers = publishers.clone();
        }
        Ok(next)
    }
}

/// A recorded fingerprint of a managed regular file and what CPS learned
/// from its verified contents.
#[derive(Clone, Debug)]
pub(crate) struct FileRecord {
    pub(crate) observation: Observation,
    /// Cached ELF metadata as JSON, when known.
    pub(crate) elf: Option<String>,
}

pub(crate) type FileRecords = BTreeMap<String, FileRecord>;

/// What a transaction learned about unchanged files before writing any.
///
/// Fingerprints describe the files on disk rather than the committed state,
/// so they are saved with the pending record instead of at commit.
#[derive(Default)]
pub(crate) struct FileUpdates<'a> {
    pub(crate) observed: Option<&'a BTreeMap<String, Observation>>,
    pub(crate) stale: Option<&'a BTreeSet<String>>,
    /// Cached ELF metadata for files whose fingerprint is unchanged.
    pub(crate) elf: Vec<(&'a str, &'a Observation, String)>,
}

#[allow(clippy::cast_possible_wrap)]
fn save_elf(
    tx: &rusqlite::Transaction<'_>,
    entries: &[(&str, &Observation, String)],
) -> Result<()> {
    let mut update = tx.prepare_cached(
        "UPDATE files SET elf=?1 WHERE path=?2 AND sha256=?3 AND ino=?4 AND size=?5
         AND mtime_ns=?6 AND ctime_ns=?7 AND mode=?8 AND uid=?9 AND gid=?10",
    )?;
    for (path, observation, elf) in entries {
        let fingerprint = &observation.fingerprint;
        update.execute(params![
            elf,
            path,
            observation.sha256,
            fingerprint.ino as i64,
            fingerprint.size as i64,
            fingerprint.mtime_ns,
            fingerprint.ctime_ns,
            fingerprint.mode,
            fingerprint.uid,
            fingerprint.gid,
        ])?;
    }
    Ok(())
}

const FILE_COLUMNS: &str =
    "path, sha256, capabilities, ino, size, mtime_ns, ctime_ns, mode, uid, gid, elf";

// SQLite stores 64-bit signed integers; inode numbers and sizes keep their bits.
#[allow(clippy::cast_possible_wrap, clippy::cast_sign_loss)]
fn file_record(row: &rusqlite::Row<'_>) -> Result<(String, FileRecord)> {
    let capabilities: Option<String> = row.get(2)?;
    let capabilities = capabilities
        .map(|json| serde_json::from_str::<FileCapabilities>(&json))
        .transpose()?;
    let fingerprint = Fingerprint {
        ino: row.get::<_, i64>(3)? as u64,
        size: row.get::<_, i64>(4)? as u64,
        mtime_ns: row.get(5)?,
        ctime_ns: row.get(6)?,
        mode: row.get(7)?,
        uid: row.get(8)?,
        gid: row.get(9)?,
    };
    Ok((
        row.get(0)?,
        FileRecord {
            observation: Observation {
                fingerprint,
                sha256: row.get(1)?,
                capabilities,
            },
            elf: row.get(10)?,
        },
    ))
}

#[allow(clippy::cast_possible_wrap)]
fn save_file_records(
    tx: &rusqlite::Transaction<'_>,
    observed: &BTreeMap<String, Observation>,
    stale: &BTreeSet<String>,
) -> Result<()> {
    let mut delete = tx.prepare_cached("DELETE FROM files WHERE path=?1")?;
    for path in stale {
        delete.execute([path])?;
    }
    let mut insert = tx.prepare_cached(&format!(
        "INSERT OR REPLACE INTO files ({FILE_COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, NULL)"
    ))?;
    for (path, observation) in observed {
        let fingerprint = &observation.fingerprint;
        insert.execute(params![
            path,
            observation.sha256,
            observation
                .capabilities
                .map(|capabilities| serde_json::to_string(&capabilities))
                .transpose()?,
            fingerprint.ino as i64,
            fingerprint.size as i64,
            fingerprint.mtime_ns,
            fingerprint.ctime_ns,
            fingerprint.mode,
            fingerprint.uid,
            fingerprint.gid,
        ])?;
    }
    Ok(())
}

pub(crate) struct Image {
    db: Connection,
    pub root: Root,
    pub(crate) state_dir: Root,
    /// The user and group that own the image state, which replace the
    /// recorded ones in its settings. `None` while root adopts the image.
    owner: Option<(u32, u32)>,
    /// How transactions on this image confine trigger handlers.
    pub(crate) trigger_sandbox: crate::triggers::Sandbox,

    _lock: crate::lock_order::Held,
}

/// Take the image lock, saying so when another CPS operation holds it.
fn lock_state(lock: &File, exclusive: bool) -> Result<()> {
    let (wait, try_now) = if exclusive {
        (
            FlockOperation::LockExclusive,
            FlockOperation::NonBlockingLockExclusive,
        )
    } else {
        (
            FlockOperation::LockShared,
            FlockOperation::NonBlockingLockShared,
        )
    };
    match flock(lock, try_now) {
        Err(Errno::WOULDBLOCK) => {
            eprintln!("Waiting for another CPS operation on this image to finish...");
            Ok(flock(lock, wait)?)
        }
        result => Ok(result?),
    }
}

/// Whether an interrupted commit left a rollback journal beside the database.
fn hot_journal(state_dir: &Root) -> Result<bool> {
    match statat(
        state_dir.as_file(),
        "state.sqlite-journal",
        AtFlags::SYMLINK_NOFOLLOW,
    ) {
        Ok(info) => Ok(info.st_size > 0),
        Err(Errno::NOENT) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn configure(db: &Connection) -> Result<()> {
    db.pragma_update(None, "synchronous", "EXTRA")?;
    Ok(())
}

/// A random image identity, a version 4 UUID.
fn new_identity() -> Result<String> {
    let mut random = [0; 16];
    SystemRandom::new()
        .fill(&mut random)
        .map_err(|_| anyhow::anyhow!("generating image identity"))?;
    Ok(uuid(random, 4))
}

/// Format 16 bytes as a UUID of the given version.
fn uuid(mut bytes: [u8; 16], version: u8) -> String {
    bytes[6] = (bytes[6] & 0x0f) | (version << 4);
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let raw = hex::encode(bytes);
    format!(
        "{}-{}-{}-{}-{}",
        &raw[..8],
        &raw[8..12],
        &raw[12..16],
        &raw[16..20],
        &raw[20..]
    )
}

pub(crate) fn create_image(
    path: &Path,
    repo: &Path,
    publisher: &str,
    trust_key: &Path,
    arch: &str,
    policy: impl Into<ImagePolicy>,
) -> Result<String> {
    let publisher = Publisher::from_config(publisher, repo, trust_key)?;
    initialize(
        path,
        Publishers::Single(publisher),
        arch,
        policy.into(),
        None,
        None,
    )
}

#[cfg(test)]
pub(crate) fn create_configured_image(path: &Path, config: &Path) -> Result<String> {
    create_configured_image_at(path, config, None, None)
}

/// Initialize a configured image at an explicit historical or candidate catalog.
pub(crate) fn create_configured_image_at(
    path: &Path,
    config: &Path,
    catalog: Option<&str>,
    primary_repo: Option<&Path>,
) -> Result<String> {
    let mut config = read_image_definition(config)?;
    if let Some(repo) = primary_repo {
        ensure!(
            catalog.is_some(),
            "a repository override requires an explicit bootstrap catalog"
        );
        config
            .publishers
            .first_mut()
            .context("missing primary publisher")?
            .repository = repo.to_owned();
    }
    if let Some(catalog) = catalog {
        crate::model::validate_digest(catalog)?;
        ensure!(
            config.release_profile.is_some(),
            "a bootstrap catalog requires a release profile"
        );
        ensure!(
            config
                .bootstrap_catalog
                .as_deref()
                .is_none_or(|configured| configured == catalog),
            "explicit bootstrap catalog differs from the image configuration"
        );
        config.bootstrap_catalog = Some(catalog.to_owned());
    }
    let publishers = configured_publishers(&config)?;
    let publishers = Publishers::new(publishers, config.release_profile)?;
    let profile = publishers.select_profile(
        config.policy.selection(&config.arch),
        config.bootstrap_catalog.as_deref(),
        None,
    )?;
    if config.bootstrap_catalog.is_some() {
        ensure!(
            profile
                .as_ref()
                .is_some_and(|profile| !profile.record.composition.is_empty()),
            "bootstrap catalog has no recorded signed composition for the profile"
        );
    }
    for publisher in publishers.as_slice() {
        if let Some(pin) = profile
            .as_ref()
            .and_then(|profile| profile.pin(&publisher.name))
        {
            catalog_index(&publisher.repo, &publisher.name, &publisher.key, Some(pin))
                .with_context(|| {
                    format!(
                        "reading pinned catalog {} for {}",
                        pin.sha256, publisher.name
                    )
                })?;
        }
    }
    initialize(
        path,
        publishers,
        &config.arch,
        config.policy,
        config.bootstrap_catalog,
        config.image_id,
    )
}

fn configured_publishers(config: &ImageDefinition) -> Result<Vec<Publisher>> {
    config
        .publishers
        .iter()
        .map(
            |PublisherConfig {
                 name,
                 repository,
                 trust_key,
                 track,
                 build_trust,
             }| {
                let mut publisher = Publisher::from_config(name, repository, trust_key)?;
                publisher.track = track.clone();
                publisher.build_trust = build_trust
                    .as_ref()
                    .map(|config| config.load(&publisher.key))
                    .transpose()
                    .with_context(|| format!("loading build trust for {name}"))?;
                Ok(publisher)
            },
        )
        .collect()
}

fn initialize(
    path: &Path,
    publishers: Publishers,
    arch: &str,
    policy: ImagePolicy,
    bootstrap_catalog: Option<String>,
    image_id: Option<String>,
) -> Result<String> {
    validate_publisher(arch).context("invalid architecture")?;
    policy.validate()?;
    let id = image_id.map_or_else(new_identity, Ok)?;
    let settings = Settings {
        format: IMAGE_FORMAT,
        id: id.clone(),
        revision: 0,
        publisher_generation: 0,
        arch: arch.to_owned(),
        facets: policy.facets,
        package_facets: policy.package_facets,
        mediators: BTreeMap::new(),
        uid: geteuid().as_raw(),
        gid: getegid().as_raw(),
        created_directories: BTreeSet::new(),
        boot_parent: None,
        boot_revision: None,
        bootstrap_catalog,
        catalog_checkpoints: BTreeMap::new(),
        profile_packages: BTreeMap::new(),
        release: None,
        profile_intent: None,
        config_updates: BTreeMap::new(),
        dormant_configs: BTreeMap::new(),
        freezes: BTreeMap::new(),
    };
    fs::create_dir_all(path)?;
    let root = Root::open(path)?;
    // An installer may mount a fresh, empty /var subvolume before creating
    // the image, so an empty `var` directory or mount point is accepted.
    let mut existing_var = false;
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        ensure!(
            entry.file_name() == VAR_DIRECTORY
                && entry.file_type()?.is_dir()
                && fs::read_dir(entry.path())?.next().is_none(),
            "image create requires an empty directory"
        );
        existing_var = true;
    }
    let scratch = tempfile::Builder::new()
        .prefix(".cps-init-")
        .tempdir_in(path)?;
    if !existing_var {
        let var = scratch.path().join(VAR_DIRECTORY);
        fs::create_dir(&var)?;
        fs::set_permissions(&var, fs::Permissions::from_mode(0o755))?;
        File::open(&var)?.sync_all()?;
    }
    let state = scratch.path().join(STATE_DIRECTORY);
    DirBuilder::new().mode(0o700).create(&state)?;
    OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(state.join("lock"))?
        .sync_all()?;
    fs::create_dir(state.join("stage"))?;
    File::open(state.join("stage"))?.sync_all()?;
    let mut db = Connection::open(state.join("state.sqlite"))?;
    configure(&db)?;
    let tx = db.transaction()?;
    tx.pragma_update(None, "application_id", IMAGE_APPLICATION_ID)?;
    tx.pragma_update(None, "user_version", IMAGE_SCHEMA_VERSION)?;
    tx.execute_batch(
        "CREATE TABLE image (id INTEGER PRIMARY KEY CHECK(id=1), data TEXT NOT NULL);
         CREATE TABLE publishers (id INTEGER PRIMARY KEY CHECK(id=1), data TEXT NOT NULL);
         CREATE TABLE installed (name TEXT PRIMARY KEY, sha256 TEXT NOT NULL,
             explicit INTEGER NOT NULL, document BLOB NOT NULL) WITHOUT ROWID;
         CREATE TABLE paths (path TEXT PRIMARY KEY, kind INTEGER NOT NULL, sha256 TEXT,
             size INTEGER, mode INTEGER, owner TEXT, group_name TEXT, target TEXT,
             capabilities TEXT, owners TEXT NOT NULL, preserve INTEGER NOT NULL,
             implicit INTEGER NOT NULL, original_name TEXT) WITHOUT ROWID;
         CREATE TABLE files (path TEXT PRIMARY KEY, sha256 TEXT NOT NULL, capabilities TEXT,
             ino INTEGER NOT NULL, size INTEGER NOT NULL, mtime_ns INTEGER NOT NULL,
             ctime_ns INTEGER NOT NULL, mode INTEGER NOT NULL, uid INTEGER NOT NULL,
             gid INTEGER NOT NULL, elf TEXT) WITHOUT ROWID;
         CREATE TABLE pending (id INTEGER PRIMARY KEY CHECK(id=1), data BLOB NOT NULL, progress TEXT NOT NULL);
         CREATE TABLE history (plan TEXT PRIMARY KEY, revision INTEGER NOT NULL);
         CREATE TABLE transaction_details (plan TEXT PRIMARY KEY, data TEXT NOT NULL, sha256 TEXT NOT NULL);
         CREATE TABLE catalog_archives (publisher TEXT PRIMARY KEY, catalog BLOB NOT NULL);
         CREATE TABLE replaced_catalog_archives (publisher TEXT PRIMARY KEY, catalog BLOB);",
    )?;
    tx.execute(
        "INSERT INTO image VALUES (1, ?1)",
        [serde_json::to_string(&settings)?],
    )?;
    tx.execute(
        "INSERT INTO publishers VALUES (1, ?1)",
        [serde_json::to_string(&publishers)?],
    )?;
    tx.commit()?;
    drop(db);
    File::open(state)?.sync_all()?;
    let source = Root::open(scratch.path())?;
    // The empty /var mount point goes first. The state goes last, and
    // publishing it creates the image.
    if !existing_var {
        renameat_with(
            source.as_file(),
            VAR_DIRECTORY,
            root.as_file(),
            VAR_DIRECTORY,
            RenameFlags::NOREPLACE,
        )
        .context("creating the /var mount point")?;
    }
    renameat_with(
        source.as_file(),
        STATE_DIRECTORY,
        root.as_file(),
        STATE_DIRECTORY,
        RenameFlags::NOREPLACE,
    )
    .context("publishing image state")?;
    root.as_file().sync_all()?;
    Ok(id)
}

const ZSTD_MAGIC: &[u8; 4] = b"\x28\xb5\x2f\xfd";
const PENDING_COMPRESS_THRESHOLD: usize = 64 * 1024;
const PENDING_DECOMPRESS_LIMIT: u64 = 512 * 1024 * 1024;
const PATH_COLUMNS: &str = "path, kind, sha256, size, mode, owner, group_name, target, capabilities, owners, preserve, implicit, original_name";

const PATH_KIND_FILE: i64 = 0;
const PATH_KIND_DIR: i64 = 1;
const PATH_KIND_SYMLINK: i64 = 2;
const PATH_KIND_HARDLINK: i64 = 3;
const PATH_KIND_SPECIAL: i64 = 4;

fn encode_manifest_doc(doc: &str) -> Result<Vec<u8>> {
    let raw = doc.as_bytes();
    if raw.len() >= 256 {
        let compressed = crate::io_util::compress_bytes(raw, 3)?;
        if compressed.len() < raw.len() {
            return Ok(compressed);
        }
    }
    Ok(raw.to_vec())
}

fn decode_manifest_doc(bytes: &[u8]) -> Result<String> {
    if bytes.starts_with(ZSTD_MAGIC) {
        let decoded = crate::io_util::decompress_bytes(bytes, crate::repo::MANIFEST_LIMIT)?;
        Ok(String::from_utf8(decoded)?)
    } else {
        Ok(std::str::from_utf8(bytes)?.to_owned())
    }
}

fn decode_installed_row(sha256: String, explicit: bool, doc: &[u8]) -> Result<Installed> {
    let document = decode_manifest_doc(doc)?;
    let published = Published::from_stored(sha256, document)?;
    Ok(Installed {
        published,
        explicit,
    })
}

#[allow(clippy::cast_possible_wrap)]
fn upsert_path(stmt: &mut rusqlite::Statement<'_>, path: &str, managed: &Managed) -> Result<()> {
    struct PathRow<'a> {
        kind: i64,
        sha256: Option<&'a str>,
        size: Option<i64>,
        mode: Option<u32>,
        owner: Option<&'a str>,
        group_name: Option<&'a str>,
        target: Option<&'a str>,
        capabilities: Option<String>,
    }

    let row = match &managed.node {
        Node::File {
            sha256,
            size,
            mode,
            owner,
            group,
            capabilities,
        } => PathRow {
            kind: PATH_KIND_FILE,
            sha256: Some(sha256.as_str()),
            size: Some(*size as i64),
            mode: Some(*mode),
            owner: Some(owner.as_str()),
            group_name: Some(group.as_str()),
            target: None,
            capabilities: capabilities.map(|caps| caps.to_string()),
        },
        Node::Dir { mode, owner, group } => PathRow {
            kind: PATH_KIND_DIR,
            sha256: None,
            size: None,
            mode: Some(*mode),
            owner: Some(owner.as_str()),
            group_name: Some(group.as_str()),
            target: None,
            capabilities: None,
        },
        Node::Symlink {
            target,
            owner,
            group,
        } => PathRow {
            kind: PATH_KIND_SYMLINK,
            sha256: None,
            size: None,
            mode: None,
            owner: Some(owner.as_str()),
            group_name: Some(group.as_str()),
            target: Some(target.as_str()),
            capabilities: None,
        },
        Node::Hardlink { target } => PathRow {
            kind: PATH_KIND_HARDLINK,
            sha256: None,
            size: None,
            mode: None,
            owner: None,
            group_name: None,
            target: Some(target.as_str()),
            capabilities: None,
        },
        Node::Special => PathRow {
            kind: PATH_KIND_SPECIAL,
            sha256: None,
            size: None,
            mode: None,
            owner: None,
            group_name: None,
            target: None,
            capabilities: None,
        },
    };
    let mut owners = String::new();
    for (idx, owner_name) in managed.owners.iter().enumerate() {
        if idx > 0 {
            owners.push('\n');
        }
        owners.push_str(owner_name);
    }
    stmt.execute(params![
        path,
        row.kind,
        row.sha256,
        row.size,
        row.mode,
        row.owner,
        row.group_name,
        row.target,
        row.capabilities,
        owners,
        i64::from(managed.preserve),
        i64::from(managed.implicit),
        managed.original_name.as_deref(),
    ])?;
    Ok(())
}

#[allow(clippy::cast_sign_loss)]
fn decode_path_row(row: &rusqlite::Row<'_>) -> Result<(String, Managed)> {
    let path: String = row.get(0)?;
    let kind: i64 = row.get(1)?;
    let node = match kind {
        PATH_KIND_FILE => {
            let caps: Option<String> = row.get(8)?;
            Node::File {
                sha256: row.get(2)?,
                size: row.get::<_, i64>(3)? as u64,
                mode: row.get(4)?,
                owner: row.get(5)?,
                group: row.get(6)?,
                capabilities: caps.as_deref().map(FileCapabilities::parse).transpose()?,
            }
        }
        PATH_KIND_DIR => Node::Dir {
            mode: row.get(4)?,
            owner: row.get(5)?,
            group: row.get(6)?,
        },
        PATH_KIND_SYMLINK => Node::Symlink {
            target: row.get(7)?,
            owner: row.get(5)?,
            group: row.get(6)?,
        },
        PATH_KIND_HARDLINK => Node::Hardlink {
            target: row.get(7)?,
        },
        PATH_KIND_SPECIAL => Node::Special,
        other => anyhow::bail!("unsupported path kind {other} for {path}"),
    };
    let owners_text: String = row.get(9)?;
    let owners = if owners_text.is_empty() {
        BTreeSet::new()
    } else {
        owners_text.split('\n').map(str::to_owned).collect()
    };
    let preserve: i64 = row.get(10)?;
    let implicit: i64 = row.get(11)?;
    let original_name: Option<String> = row.get(12)?;
    Ok((
        path,
        Managed {
            node,
            owners,
            preserve: preserve != 0,
            implicit: implicit != 0,
            original_name,
        },
    ))
}

fn decode<T: DeserializeOwned>(db: &Connection, sql: &str) -> Result<T> {
    Ok(serde_json::from_str(
        &db.query_row(sql, [], |row| row.get::<_, String>(0))?,
    )?)
}

impl Image {
    pub(crate) fn open(path: &Path, exclusive: bool) -> Result<Self> {
        Self::open_database(
            Root::open(path)?,
            exclusive,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
            false,
        )
    }

    /// Open an image that an unprivileged user created, for root to adopt.
    pub(crate) fn open_for_adoption(root: Root) -> Result<Self> {
        Self::open_owned(
            root,
            true,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
            false,
            StateOwner::Adopting,
        )
    }

    pub(crate) fn open_query(path: &Path) -> Result<Self> {
        Self::open_query_root(Root::open(path)?)
    }

    pub(crate) fn open_query_root(root: Root) -> Result<Self> {
        Self::open_database(
            root,
            false,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            false,
        )
    }

    pub(crate) fn open_for_apply(path: &Path) -> Result<Self> {
        Self::open_database(
            Root::open(path)?,
            true,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
            true,
        )
    }

    pub(crate) fn open_for_live_apply(root: Root, id: &str, revision: u64) -> Result<Self> {
        let image = Self::open_database(
            root,
            true,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
            false,
        )?;
        let settings = image.settings()?;
        ensure!(
            settings.id == id && settings.boot_revision() == revision,
            "the running image differs from its boot entry"
        );
        Ok(image)
    }

    fn open_database(
        root: Root,
        exclusive: bool,
        flags: rusqlite::OpenFlags,
        package_write: bool,
    ) -> Result<Self> {
        Self::open_owned(root, exclusive, flags, package_write, StateOwner::Caller)
    }

    fn open_owned(
        root: Root,
        exclusive: bool,
        flags: rusqlite::OpenFlags,
        package_write: bool,
        owner: StateOwner,
    ) -> Result<Self> {
        let state_dir = root.open_image_state_for(owner)?;
        // The lock, the database and the files SQLite keeps beside it control
        // the image as much as the directories above them.
        let mut checker = owner.checker();
        for &name in STATE_FILES {
            match statat(state_dir.as_file(), name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(info) => {
                    ensure!(
                        FileType::from_raw_mode(info.st_mode) == FileType::RegularFile,
                        "/{STATE_DIRECTORY}/{name} is not a regular file"
                    );
                    let metadata =
                        fs::symlink_metadata(Root::fd_path(state_dir.as_file()).join(name))?;
                    checker.check(&format!("/{STATE_DIRECTORY}/{name}"), &metadata)?;
                }
                Err(Errno::NOENT) if !matches!(name, "lock" | "state.sqlite") => {}
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("checking /{STATE_DIRECTORY}/{name}"));
                }
            }
        }
        let state_metadata = state_dir.as_file().metadata()?;
        let lock = state_dir.file("lock")?;
        lock_state(&lock, exclusive)?;
        if package_write {
            crate::boot::check_package_write_root(&root)?;
        }
        state_dir.file("state.sqlite")?;
        let database = Root::fd_path(state_dir.as_file()).join("state.sqlite");
        if !exclusive && hot_journal(&state_dir)? {
            // A crash during a commit leaves a journal that only a writer can
            // roll back; a read-only connection fails with
            // SQLITE_READONLY_ROLLBACK. Roll it back under the exclusive lock.
            flock(&lock, FlockOperation::LockExclusive)?;
            Connection::open_with_flags(&database, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
                .and_then(|db| {
                    db.pragma_query_value(None, "schema_version", |row| row.get::<_, i64>(0))
                })
                .context(
                    "recovering the image database from an interrupted commit; run cps as the \
                     image owner once to roll it back",
                )?;
            flock(&lock, FlockOperation::LockShared)?;
        }
        let db = Connection::open_with_flags(&database, flags)?;
        let application_id =
            db.pragma_query_value(None, "application_id", |row| row.get::<_, i32>(0))?;
        ensure!(
            application_id == IMAGE_APPLICATION_ID,
            "unsupported image database layout"
        );
        let schema = db.pragma_query_value(None, "user_version", |row| row.get::<_, i32>(0))?;
        ensure!(
            schema == IMAGE_SCHEMA_VERSION,
            "image database schema version {schema} is not supported; this cps reads version \
             {IMAGE_SCHEMA_VERSION} (pre-release schema v1 images must be recreated)"
        );
        if flags.contains(rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE) {
            configure(&db)?;
        }
        let image = Self {
            root,
            db,
            state_dir,
            owner: (owner == StateOwner::Caller)
                .then(|| (state_metadata.uid(), state_metadata.gid())),

            trigger_sandbox: crate::triggers::Sandbox::default(),
            _lock: crate::lock_order::Held::new(crate::lock_order::Level::Image, lock),
        };
        let settings = image.settings()?;
        let adopting = image.adoption()?;
        match owner {
            StateOwner::Caller if adopting.is_some() => anyhow::bail!(
                "root's adoption of this image did not finish; run `cps image adopt` on it again"
            ),
            StateOwner::Caller if settings.ownership() == Ownership::Creator => image
                .root
                .accounts()
                .map_to_creator(settings.uid, settings.gid),
            StateOwner::Caller => {}
            StateOwner::Adopting => {
                let (uid, gid) = match adopting {
                    // Once the adoption is recorded only the marker is left,
                    // and adopting the image again just removes it.
                    Some(creator) if settings.uid == 0 => creator,
                    Some(creator) => {
                        ensure!(
                            creator == (settings.uid, settings.gid),
                            "the adoption marker names UID {}, but the image belongs to UID {}",
                            creator.0,
                            settings.uid
                        );
                        creator
                    }
                    None => {
                        ensure!(settings.uid != 0, "the image already belongs to root");
                        (settings.uid, settings.gid)
                    }
                };
                // The creator controls the database, so its recorded owner
                // must also be the user who owns the image's state.
                if settings.uid != 0
                    && let Some(owner) = checker.creator()
                {
                    ensure!(
                        owner == uid,
                        "the image records UID {uid} as its creator, but its state belongs to \
                         UID {owner}"
                    );
                }
                image.root.accounts().adopt_from_creator(uid, gid);
            }
        }
        Ok(image)
    }

    pub(crate) fn publishers(&self) -> Result<Publishers> {
        let publishers: Publishers = decode(&self.db, "SELECT data FROM publishers WHERE id=1")?;
        publishers.validate()?;
        Ok(publishers)
    }

    pub(crate) fn installed(&self) -> Result<BTreeMap<String, Installed>> {
        let mut statement = self
            .db
            .prepare("SELECT name, sha256, explicit, document FROM installed")?;
        let mut rows = statement.query([])?;
        let mut result = BTreeMap::new();
        let mut chunk = Vec::with_capacity(64);
        // Decode in bounded chunks with bounded concurrency so raw compressed
        // documents are freed promptly instead of accumulating alongside parsed
        // manifests.
        const CHUNK_SIZE: usize = 64;
        const MANIFEST_DECODERS: usize = 8;
        while let Some(row) = rows.next()? {
            chunk.push((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)? != 0,
                row.get::<_, Vec<u8>>(3)?,
            ));
            if chunk.len() >= CHUNK_SIZE {
                let decoded = crate::parallel::map_on(
                    MANIFEST_DECODERS,
                    &chunk,
                    |(name, sha256, explicit, doc)| {
                        Ok((
                            name.clone(),
                            decode_installed_row(sha256.clone(), *explicit, doc)?,
                        ))
                    },
                )?;
                result.extend(decoded);
                chunk.clear();
            }
        }
        if !chunk.is_empty() {
            let decoded = crate::parallel::map_on(
                MANIFEST_DECODERS,
                &chunk,
                |(name, sha256, explicit, doc)| {
                    Ok((
                        name.clone(),
                        decode_installed_row(sha256.clone(), *explicit, doc)?,
                    ))
                },
            )?;
            result.extend(decoded);
        }
        Ok(result)
    }

    pub(crate) fn installed_package(&self, name: &str) -> Result<Option<Installed>> {
        let row: Option<(String, i64, Vec<u8>)> = self
            .db
            .query_row(
                "SELECT sha256, explicit, document FROM installed WHERE name=?1",
                [name],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        row.map(|(sha256, explicit, doc)| decode_installed_row(sha256, explicit != 0, &doc))
            .transpose()
    }

    pub(crate) fn managed_path(&self, path: &str) -> Result<Option<Managed>> {
        let mut stmt = self
            .db
            .prepare_cached(&format!("SELECT {PATH_COLUMNS} FROM paths WHERE path=?1"))?;
        let mut rows = stmt.query([path])?;
        rows.next()?
            .map(|row| Ok(decode_path_row(row)?.1))
            .transpose()
    }

    fn load_paths(&self) -> Result<BTreeMap<String, Managed>> {
        let mut statement = self
            .db
            .prepare(&format!("SELECT {PATH_COLUMNS} FROM paths"))?;
        let mut rows = statement.query([])?;
        let mut paths = BTreeMap::new();
        while let Some(row) = rows.next()? {
            let (path, managed) = decode_path_row(row)?;
            paths.insert(path, managed);
        }
        Ok(paths)
    }

    pub(crate) fn settings(&self) -> Result<Settings> {
        let mut settings: Settings = decode(&self.db, "SELECT data FROM image WHERE id=1")?;
        // Ownership follows the image state on disk, so an image that root
        // adopted is root's even before its settings are written again.
        if let Some((uid, gid)) = self.owner {
            settings.uid = uid;
            settings.gid = gid;
        }
        ensure!(settings.format == IMAGE_FORMAT, "unsupported image format");
        ensure!(
            settings
                .boot_revision
                .is_none_or(|revision| revision < settings.revision)
                && settings.boot_parent.as_ref().is_none_or(|parent| {
                    parent.source_revision.is_none_or(|revision| {
                        parent.revision < revision && revision < settings.revision
                    })
                }),
            "invalid boot revision"
        );
        Ok(settings)
    }

    /// Read the archived build receipt for an installed manifest digest, if any.
    pub(crate) fn read_build_receipt(
        &self,
        manifest: &str,
    ) -> Result<Option<crate::repo::BuildReceipt>> {
        if !builds::exists(&self.db)? {
            return Ok(None);
        }
        Ok(builds::read(&self.db, manifest)?.map(|(receipt, _)| receipt))
    }

    pub(crate) fn state(&self) -> Result<State> {
        let settings = self.settings()?;
        let publishers = self.publishers()?;
        ensure!(
            settings.bootstrap_catalog.is_none()
                || (publishers.release_profile().is_some()
                    && settings.catalog_checkpoints.is_empty()),
            "bootstrap catalog requires an unprovisioned release profile"
        );
        ensure!(
            settings.profile_packages.is_empty()
                || (publishers.release_profile().is_some()
                    && settings.bootstrap_catalog.is_none()
                    && !settings.catalog_checkpoints.is_empty()),
            "protected packages require an installed signed profile"
        );
        ensure!(
            settings
                .release
                .as_ref()
                .is_none_or(|release| release.packages == settings.profile_packages),
            "the recorded release differs from the protected packages"
        );
        ensure!(
            !matches!(
                publishers,
                Publishers::Profiled {
                    signed_count: Some(_),
                    ..
                }
            ) || !settings.profile_packages.is_empty()
                || (settings.revision == 0 && settings.bootstrap_catalog.is_some()),
            "local publishers require an installed signed profile composition"
        );
        for (publisher, checkpoint) in &settings.catalog_checkpoints {
            ensure!(
                publishers.get(publisher).is_some(),
                "checkpoint for unconfigured publisher {publisher}"
            );
            validate_digest(&checkpoint.catalog).context("invalid catalog checkpoint digest")?;
        }
        let paths = self.load_paths()?;
        let mut dormant_identities = BTreeSet::new();
        for (path, config) in &settings.dormant_configs {
            crate::model::validate_path(path)?;
            ensure!(
                (config.retained || publishers.release_profile().is_none())
                    && (!config.retained || config.local.is_some())
                    && publishers.get(&config.publisher).is_some()
                    && !paths.contains_key(path)
                    && dormant_identities.insert((&config.publisher, &config.identity))
                    && matches!(
                        &config.vendor,
                        Node::File {
                            capabilities: None,
                            ..
                        }
                    )
                    && config.local.as_ref().is_none_or(|local| matches!(
                        local,
                        Node::File {
                            capabilities: None,
                            ..
                        }
                    ))
                    && config
                        .pending_revision
                        .is_none_or(|revision| (1..=settings.revision).contains(&revision)),
                "invalid disabled configuration record for {path}"
            );
        }
        let installed = self.installed()?;
        settings.check_profile_packages(&installed)?;
        settings.check_profile_intent(&installed)?;
        crate::plan::freeze::check(&settings.freezes, &installed)?;
        Ok(State {
            settings,
            publishers,
            installed,
            paths,
        })
    }

    pub(crate) fn fork_for_boot(&self, parent: BootParent) -> Result<Settings> {
        self.require_clean()?;
        let mut settings = self.settings()?;
        ensure!(
            settings.id == parent.id
                && parent.image_revision().checked_add(1) == Some(settings.revision),
            "staged image does not descend from the requested base"
        );
        settings.id = new_identity()?;
        settings.boot_parent = Some(parent);
        settings.boot_revision = None;
        self.db.execute(
            "UPDATE image SET data=?1 WHERE id=1",
            [serde_json::to_string(&settings)?],
        )?;
        Ok(settings)
    }

    /// Give this image a new identity as a known-good backup of its source.
    ///
    /// The backup keeps the package revision as its boot revision, so its
    /// boot entry ID differs from the source's.
    pub(crate) fn fork_for_backup(&self) -> Result<Settings> {
        self.require_clean()?;
        let mut settings = self.settings()?;
        settings.id = new_identity()?;
        settings.boot_parent = None;
        settings.boot_revision = None;
        self.db.execute(
            "UPDATE image SET data=?1 WHERE id=1",
            [serde_json::to_string(&settings)?],
        )?;
        Ok(settings)
    }

    /// Record pending configuration updates at the current revision for
    /// preserved files whose vendor copies are already in place.
    pub(crate) fn add_config_updates(&self, paths: &[String]) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        self.require_clean()?;
        let mut settings = self.settings()?;
        let revision = settings.revision;
        ensure!(revision > 0, "no revision for configuration updates");
        for path in paths {
            crate::model::validate_path(path)?;
            ensure!(
                self.managed_path(path)?
                    .is_some_and(|managed| managed.preserve),
                "{path} is not preserved configuration"
            );
            settings.config_updates.insert(path.clone(), revision);
        }
        self.db.execute(
            "UPDATE image SET data=?1 WHERE id=1",
            [serde_json::to_string(&settings)?],
        )?;
        Ok(())
    }

    /// Open an image root exclusively without the package-write checks.
    pub(crate) fn open_exclusive_root(root: Root) -> Result<Self> {
        Self::open_database(
            root,
            true,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
            false,
        )
    }

    pub(crate) fn stage(&self) -> Result<Root> {
        self.state_dir.subdir("stage")
    }

    pub(crate) fn archived_build(&self, manifest: &str) -> Result<Option<(BuildReceipt, Vec<u8>)>> {
        if !builds::exists(&self.db)? {
            return Ok(None);
        }
        builds::read(&self.db, manifest)
    }

    /// The pending transaction's journal and its progress, if any.
    pub(crate) fn pending<J: DeserializeOwned, P: DeserializeOwned>(
        &self,
    ) -> Result<Option<(J, P)>> {
        let record = self
            .db
            .query_row("SELECT data, progress FROM pending WHERE id=1", [], |row| {
                let data = match row.get_ref(0)? {
                    rusqlite::types::ValueRef::Text(bytes)
                    | rusqlite::types::ValueRef::Blob(bytes) => bytes.to_vec(),
                    _ => {
                        return Err(rusqlite::Error::InvalidColumnType(
                            0,
                            "data".into(),
                            rusqlite::types::Type::Blob,
                        ));
                    }
                };
                Ok((data, row.get::<_, String>(1)?))
            })
            .optional()?;
        record
            .map(|(journal, progress)| {
                let journal = if journal.starts_with(ZSTD_MAGIC) {
                    crate::io_util::decompress_bytes(&journal, PENDING_DECOMPRESS_LIMIT)?
                } else {
                    journal
                };
                Ok((
                    serde_json::from_slice(&journal)?,
                    serde_json::from_str(&progress)?,
                ))
            })
            .transpose()
    }

    /// The creator's user and group while root's adoption of the image is
    /// unfinished. The marker is written before adoption changes any owner
    /// and removed once the image records root as its owner.
    ///
    /// Only root writes the marker, so a marker that root does not own is
    /// one the creator planted, and is refused.
    pub(crate) fn adoption(&self) -> Result<Option<(u32, u32)>> {
        let mut file = match self.state_dir.file(ADOPTING) {
            Ok(file) => file,
            Err(error) if error.downcast_ref::<Errno>() == Some(&Errno::NOENT) => return Ok(None),
            Err(error) => return Err(error),
        };
        let metadata = file.metadata()?;
        ensure!(
            metadata.uid() == 0 && metadata.mode() & 0o022 == 0,
            "/{STATE_DIRECTORY}/{ADOPTING} was not written by root"
        );
        let mut text = String::new();
        std::io::Read::read_to_string(&mut file, &mut text)?;
        let creator = text
            .trim()
            .split_once(':')
            .and_then(|(uid, gid)| Some((uid.parse().ok()?, gid.parse().ok()?)))
            .with_context(|| format!("invalid adoption marker {text:?}"))?;
        Ok(Some(creator))
    }

    /// Record durably that root is adopting the creator's image.
    pub(crate) fn begin_adoption(&self, (uid, gid): (u32, u32)) -> Result<()> {
        let directory = Root::fd_path(self.state_dir.as_file());
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(directory.join(ADOPTING))?;
        std::io::Write::write_all(&mut file, format!("{uid}:{gid}\n").as_bytes())?;
        file.sync_all()?;
        self.state_dir.as_file().sync_all()?;
        Ok(())
    }

    /// Remove the adoption marker once the adoption is recorded.
    pub(crate) fn finish_adoption(&self) -> Result<()> {
        match rustix::fs::unlinkat(self.state_dir.as_file(), ADOPTING, AtFlags::empty()) {
            Ok(()) | Err(Errno::NOENT) => {}
            Err(error) => return Err(error.into()),
        }
        self.state_dir.as_file().sync_all()?;
        Ok(())
    }

    /// Record that root adopted the image: its settings with root as owner,
    /// the path index under named ownership, and the fingerprints of files
    /// whose contents adoption left alone.
    pub(crate) fn record_adoption(
        &mut self,
        settings: &Settings,
        paths: &BTreeMap<String, Managed>,
        observed: &BTreeMap<String, Observation>,
    ) -> Result<()> {
        let tx = self.db.transaction()?;
        tx.execute(
            "UPDATE image SET data=?1 WHERE id=1",
            [serde_json::to_string(settings)?],
        )?;
        tx.execute("DELETE FROM paths", [])?;
        {
            let mut insert = tx.prepare(&format!(
                "INSERT INTO paths ({PATH_COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)"
            ))?;
            for (path, managed) in paths {
                upsert_path(&mut insert, path, managed)?;
            }
        }
        tx.execute("DELETE FROM files", [])?;
        save_file_records(&tx, observed, &BTreeSet::new())?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn require_clean(&self) -> Result<()> {
        let pending: bool =
            self.db
                .query_row("SELECT EXISTS(SELECT 1 FROM pending)", [], |row| row.get(0))?;
        ensure!(
            !pending,
            "image has an incomplete transaction; finish it with cps resume, or undo it \
             with cps abort (cps status shows it; pass --root for an inactive image)"
        );
        Ok(())
    }

    pub(crate) fn verify_catalog_archives(&self, state: &State) -> Result<()> {
        catalogs::verify(&self.db, state)
    }

    pub(crate) fn verify_catalog_archives_for(
        &self,
        settings: &Settings,
        publishers: &Publishers,
        installed: &BTreeMap<String, Installed>,
    ) -> Result<()> {
        catalogs::verify_parts(&self.db, settings, publishers, installed)
    }

    /// Start a pending transaction: its journal, which never changes, and
    /// its initial progress, which `update_pending` advances.
    pub(crate) fn record_pending(
        &mut self,
        journal: &impl Serialize,
        progress: &impl Serialize,
        next: &State,
        receipts: &[BuildReceipt],
        repo_backed: bool,
        files: &FileUpdates<'_>,
    ) -> Result<()> {
        let tx = self.db.transaction()?;
        save_file_records(
            &tx,
            files.observed.unwrap_or(&BTreeMap::new()),
            files.stale.unwrap_or(&BTreeSet::new()),
        )?;
        save_elf(&tx, &files.elf)?;
        if repo_backed {
            catalogs::save(&tx, next)?;
        }
        catalogs::verify(&tx, next)?;
        builds::save(&tx, &next.publishers, receipts)?;
        let journal_json = serde_json::to_string(journal)?;
        ensure!(
            journal_json.len() as u64 <= PENDING_DECOMPRESS_LIMIT,
            "pending transaction journal ({} bytes) exceeds maximum supported size ({PENDING_DECOMPRESS_LIMIT} bytes)",
            journal_json.len()
        );
        let progress_json = serde_json::to_string(progress)?;
        if journal_json.len() > PENDING_COMPRESS_THRESHOLD {
            let compressed = crate::io_util::compress_bytes(journal_json.as_bytes(), 1)?;
            tx.execute(
                "INSERT INTO pending VALUES (1, ?1, ?2)",
                params![compressed, progress_json],
            )?;
        } else {
            tx.execute(
                "INSERT INTO pending VALUES (1, ?1, ?2)",
                params![journal_json, progress_json],
            )?;
        }
        Ok(tx.commit()?)
    }

    /// Load recorded file fingerprints, for every path or only selected ones.
    pub(crate) fn file_records(&self, selected: Option<&BTreeSet<&str>>) -> Result<FileRecords> {
        let mut records = BTreeMap::new();
        if let Some(selected) = selected {
            let mut statement = self
                .db
                .prepare_cached(&format!("SELECT {FILE_COLUMNS} FROM files WHERE path=?1"))?;
            for path in selected {
                let mut rows = statement.query([path])?;
                if let Some(row) = rows.next()? {
                    let (path, record) = file_record(row)?;
                    records.insert(path, record);
                }
            }
        } else {
            let mut statement = self
                .db
                .prepare(&format!("SELECT {FILE_COLUMNS} FROM files"))?;
            let mut rows = statement.query([])?;
            while let Some(row) = rows.next()? {
                let (path, record) = file_record(row)?;
                records.insert(path, record);
            }
        }
        Ok(records)
    }

    /// Record the pending transaction's progress. Only the small progress
    /// record is rewritten, never the journal.
    pub(crate) fn update_pending(&self, progress: &impl Serialize) -> Result<()> {
        let changed = self.db.execute(
            "UPDATE pending SET progress=?1 WHERE id=1",
            [serde_json::to_string(progress)?],
        )?;
        ensure!(changed == 1, "no pending transaction to update");
        Ok(())
    }

    pub(crate) fn applied(&self, plan: &str) -> Result<Option<u64>> {
        Ok(self
            .db
            .query_row(
                "SELECT revision FROM history WHERE plan=?1",
                [plan],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Commit a pending transaction by applying its recorded delta.
    ///
    /// Only changed package and path rows are written, in one SQLite
    /// transaction that also records history and clears the pending record.
    /// `written` lists every path the transaction wrote, whose recorded
    /// fingerprints are dropped; `observed` adds new settled fingerprints of
    /// files the transaction verified but did not write.
    pub(crate) fn commit(
        &mut self,
        plan: &str,
        delta: &StateDelta,
        next: &State,
        written: &BTreeSet<&str>,
        observed: &BTreeMap<String, Observation>,
        details: &history::TransactionDetails,
    ) -> Result<()> {
        let tx = self.db.transaction()?;
        tx.execute(
            "UPDATE image SET data=?1 WHERE id=1",
            [serde_json::to_string(&delta.settings)?],
        )?;
        // A transaction changes publishers only by advancing their pinned
        // trust roots, which the plan checked.
        tx.execute(
            "UPDATE publishers SET data=?1 WHERE id=1",
            [serde_json::to_string(&next.publishers)?],
        )?;
        {
            let mut upsert = tx.prepare(
                "INSERT OR REPLACE INTO installed (name, sha256, explicit, document) VALUES (?1, ?2, ?3, ?4)",
            )?;
            let mut delete = tx.prepare("DELETE FROM installed WHERE name=?1")?;
            let to_encode: Vec<(&str, &Installed)> = delta
                .installed
                .iter()
                .filter_map(|(name, pkg)| Some((name.as_str(), pkg.as_ref()?)))
                .collect();
            let encoded = crate::parallel::map(&to_encode, |(name, package)| {
                let doc = encode_manifest_doc(package.published.document())?;
                Ok((
                    *name,
                    package.published.sha256.as_str(),
                    i64::from(package.explicit),
                    doc,
                ))
            })?;
            for (name, sha256, explicit, doc) in encoded {
                upsert.execute(params![name, sha256, explicit, doc])?;
            }
            for (name, package) in &delta.installed {
                if package.is_none() {
                    ensure!(
                        delete.execute([name])? == 1,
                        "committed package {name} disappeared"
                    );
                }
            }
        }
        builds::prune(&tx, next)?;
        {
            let mut upsert = tx.prepare(&format!(
                "INSERT OR REPLACE INTO paths ({PATH_COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)"
            ))?;
            let mut delete = tx.prepare("DELETE FROM paths WHERE path=?1")?;
            for (path, managed) in &delta.paths {
                match managed {
                    Some(managed) => upsert_path(&mut upsert, path, managed)?,
                    None => ensure!(
                        delete.execute([path])? == 1,
                        "committed path {path} disappeared"
                    ),
                }
            }
        }
        let forgotten: BTreeSet<String> = delta
            .paths
            .keys()
            .map(String::as_str)
            .chain(written.iter().copied())
            .map(str::to_owned)
            .collect();
        let observed: BTreeMap<_, _> = observed
            .iter()
            .filter(|(path, _)| {
                !forgotten.contains(path.as_str()) && next.paths.contains_key(path.as_str())
            })
            .map(|(path, observation)| (path.clone(), observation.clone()))
            .collect();
        save_file_records(&tx, &observed, &forgotten)?;
        tx.execute(
            "INSERT INTO history VALUES (?1, ?2)",
            params![plan, next.settings.revision],
        )?;
        history::record(&tx, plan, next.settings.revision, details)?;
        tx.execute("DELETE FROM replaced_catalog_archives", [])?;
        tx.execute("DELETE FROM pending WHERE id=1", [])?;
        tx.commit()?;
        Ok(())
    }

    /// Drop an aborted pending transaction, leaving the committed revision.
    ///
    /// The files are back in their committed state. One SQLite transaction
    /// restores the catalog archives and build receipts that the pending
    /// record replaced, forgets the fingerprints of every journaled path,
    /// records fingerprints the abort verified, and deletes the record.
    pub(crate) fn abort_pending(
        &mut self,
        written: &BTreeSet<&str>,
        observed: &BTreeMap<String, Observation>,
        base: &State,
    ) -> Result<()> {
        let tx = self.db.transaction()?;
        tx.execute_batch(
            "DELETE FROM catalog_archives WHERE publisher IN
                 (SELECT publisher FROM replaced_catalog_archives WHERE catalog IS NULL);
             INSERT OR REPLACE INTO catalog_archives
                 SELECT publisher, catalog FROM replaced_catalog_archives WHERE catalog IS NOT NULL;
             DELETE FROM replaced_catalog_archives;",
        )?;
        catalogs::verify(&tx, base).context("restoring the committed catalog archives")?;
        builds::prune(&tx, base)?;
        let forgotten: BTreeSet<String> = written.iter().map(|path| (*path).to_owned()).collect();
        let observed: BTreeMap<_, _> = observed
            .iter()
            .filter(|(path, _)| {
                !forgotten.contains(path.as_str()) && base.paths.contains_key(path.as_str())
            })
            .map(|(path, observation)| (path.clone(), observation.clone()))
            .collect();
        save_file_records(&tx, &observed, &forgotten)?;
        ensure!(
            tx.execute("DELETE FROM pending WHERE id=1", [])? == 1,
            "no pending transaction to abort"
        );
        tx.commit()?;
        Ok(())
    }
}
