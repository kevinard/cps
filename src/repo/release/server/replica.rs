//! Keep a full replica of a CPS web root, verified before it is served.
//!
//! A replica reads the source like a client: it follows the signed
//! timestamp to the snapshot and the targets roles, verifies that metadata
//! against the TUF root, and only then copies the targets the verified roles
//! list. It reuses unchanged files from the served tree by hard link once
//! their digests match, or once a private record shows they are the very
//! files it verified before, unchanged since. It keeps the previous
//! release's files for clients that are mid-download. A source that serves
//! expired, forged, or older metadata leaves the replica unchanged. When the
//! source serves what the replica already has, the served tree is verified
//! and left untouched, or rebuilt from the source if it is damaged.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use futures_util::{StreamExt, TryStreamExt, stream};
use reqwest::Client;
use rustix::fs::{FlockOperation, RenameFlags, flock, renameat_with};
use sha2::{Digest, Sha256};
use tough::RepositoryLoader;
use url::Url;

use super::{
    DESCRIPTOR, DESCRIPTOR_LIMIT, DOWNLOADS, Descriptor, Hashing, PUBLISHER_NAME_TARGET,
    ROLE_LIMIT, ROOT_LIMIT, TIMESTAMP_LIMIT, TRUST_ROOT_TARGET, TUF_LIMITS, copy_buffered,
    mirror_base,
    pack::{INDEX_LIMIT, INDEX_TARGET, MirrorIndex},
    read_tuf_root,
    web_files::{
        Stamp, Verified, create_public, create_public_dir, fd_url, link_or_copy, open_served,
        read_optional, write_public,
    },
};
use crate::{
    model::{digest_reader, validate_publisher},
    parallel,
    repo::{Batch, keys::trust::TRUST_ROOT_LIMIT, lock_file, read_limited},
    transport::{self, TransferBudget, TransferLimits, https_client},
};

const MAX_TARGETS: usize = 1 << 20;
/// CPS publishes the targets role and the `objects` delegation.
const MAX_ROLES: usize = 32;
/// All metadata of one release that is read before it is verified.
const METADATA_LIMIT: u64 = 512 << 20;

/// Where a replica copies from: a served web root on this host or over HTTPS.
/// Every remote body counts against one transfer deadline and throughput
/// floor, so a slow or endless source cannot hold the replica lock.
enum Source {
    Local(PathBuf),
    Remote(Client, Url, TransferBudget),
}

impl Source {
    fn open(source: &str) -> Result<(Self, Option<File>)> {
        if source.starts_with('/') {
            let path = fs::canonicalize(source)
                .with_context(|| format!("opening the source web root {source}"))?;
            // The origin's deployment holds this lock while it publishes.
            let lock = File::open(&path)?;
            flock(&lock, FlockOperation::LockShared)?;
            return Ok((Self::Local(path), Some(lock)));
        }
        let url = mirror_base(source)?;
        ensure!(
            url.scheme() == "https",
            "replicate from an absolute path or an https:// URL"
        );
        let budget = TransferLimits::from_env()?.start();
        Ok((Self::Remote(https_client().build()?, url, budget), None))
    }

    fn describe(&self) -> String {
        match self {
            Self::Local(path) => path.display().to_string(),
            Self::Remote(_, url, _) => url.to_string(),
        }
    }

    /// A small file, or `None` when the source does not have it.
    async fn read(&self, name: &str, limit: u64) -> Result<Option<Vec<u8>>> {
        let result = match self {
            Self::Local(path) => read_optional(&path.join(name), limit),
            Self::Remote(client, base, budget) => {
                Ok(transport::get_bytes(client, base.join(name)?, limit, Some(budget)).await?)
            }
        };
        result.with_context(|| format!("reading {name} from {}", self.describe()))
    }

    /// Copy signed targets into the directory `tree`, checking the length and
    /// digest of each. The caller flushes the whole tree once instead of
    /// every file.
    async fn copy_all(&self, tree: &Path, wanted: &[(&String, &(u64, String))]) -> Result<()> {
        match self {
            Self::Local(path) => {
                parallel::map(wanted, |(file, expected)| {
                    let name = format!("targets/{file}");
                    let mut output = Hashing::new(create_public(&tree.join(&name))?);
                    let mut source =
                        File::open(path.join(&name))?.take(expected.0.saturating_add(1));
                    copy_buffered(&mut source, &mut output)?;
                    check_copy(&name, output, expected)
                })?;
                Ok(())
            }
            Self::Remote(client, base, budget) => {
                stream::iter(wanted)
                    .map(|(file, expected)| async move {
                        let name = format!("targets/{file}");
                        let mut output = Hashing::new(create_public(&tree.join(&name))?);
                        let response = transport::get_ok(client, base.join(&name)?, Some(budget))
                            .await
                            .with_context(|| format!("fetching {name}"))?;
                        let mut left = expected.0;
                        transport::stream_body(response, Some(budget), None, |chunk| {
                            left = left
                                .checked_sub(chunk.len() as u64)
                                .with_context(|| format!("{name} exceeds its signed length"))?;
                            anyhow::Ok(output.write_all(chunk)?)
                        })
                        .await?;
                        check_copy(&name, output, expected)
                    })
                    .buffer_unordered(DOWNLOADS)
                    .try_for_each(|()| async { Ok(()) })
                    .await
            }
        }
    }
}

fn check_copy(name: &str, copy: Hashing<File>, (length, sha256): &(u64, String)) -> Result<()> {
    let copy = copy.finish();
    ensure!(
        copy.length == *length && copy.sha256 == *sha256,
        "{name} does not match its signed length and digest"
    );
    Ok(())
}

/// The files one signed release consists of.
#[derive(Default)]
struct Release {
    /// The snapshot file name, which identifies the release's files.
    snapshot: String,
    /// Versioned metadata files, by name, with their bytes.
    metadata: BTreeMap<String, Vec<u8>>,
    /// Target files, by consistent-snapshot name, with length and SHA-256.
    targets: BTreeMap<String, (u64, String)>,
}

fn version_of(document: &serde_json::Value, role: &str) -> Result<u64> {
    document["signed"]["version"]
        .as_u64()
        .filter(|version| *version >= 1)
        .with_context(|| format!("invalid {role} version"))
}

fn parse(bytes: &[u8], name: &str) -> Result<serde_json::Value> {
    serde_json::from_slice(bytes).with_context(|| format!("parsing {name}"))
}

/// Follow a timestamp to every file of its release, reading through `read`.
async fn walk<F, Fut>(timestamp: &[u8], read: F) -> Result<Release>
where
    F: Fn(String, u64) -> Fut,
    Fut: std::future::Future<Output = Result<Option<Vec<u8>>>>,
{
    let document = parse(timestamp, "timestamp.json")?;
    version_of(&document, "timestamp")?;
    let mut release = Release::default();
    let snapshot_version = document["signed"]["meta"]["snapshot.json"]["version"]
        .as_u64()
        .context("the timestamp lists no snapshot")?;
    let snapshot_name = format!("{snapshot_version}.snapshot.json");
    let snapshot = read(format!("metadata/{snapshot_name}"), ROLE_LIMIT)
        .await?
        .with_context(|| format!("missing {snapshot_name}"))?;
    let meta = parse(&snapshot, &snapshot_name)?["signed"]["meta"]
        .as_object()
        .context("invalid snapshot")?
        .clone();
    release.snapshot.clone_from(&snapshot_name);
    let mut total = snapshot.len() as u64;
    release.metadata.insert(snapshot_name, snapshot);
    ensure!(
        meta.len() <= MAX_ROLES,
        "the snapshot lists {} roles; a CPS release has at most {MAX_ROLES}",
        meta.len()
    );
    for (role, entry) in meta {
        ensure!(
            role.ends_with(".json")
                && role
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte)),
            "unexpected role {role} in the snapshot"
        );
        let version = entry["version"]
            .as_u64()
            .with_context(|| format!("invalid version for {role}"))?;
        let name = format!("{version}.{role}");
        let bytes = read(format!("metadata/{name}"), ROLE_LIMIT)
            .await?
            .with_context(|| format!("missing {name}"))?;
        total += bytes.len() as u64;
        ensure!(
            total <= METADATA_LIMIT,
            "the release metadata exceeds {METADATA_LIMIT} bytes"
        );
        if let Some(expected) = entry["hashes"]["sha256"].as_str() {
            ensure!(
                hex::encode(Sha256::digest(&bytes)) == expected,
                "{name} does not match the snapshot"
            );
        }
        for (target, details) in parse(&bytes, &name)?["signed"]["targets"]
            .as_object()
            .context("invalid targets role")?
        {
            let length = details["length"]
                .as_u64()
                .with_context(|| format!("invalid length for target {target}"))?;
            let sha256 = details["hashes"]["sha256"]
                .as_str()
                .filter(|hash| {
                    hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
                .with_context(|| format!("invalid digest for target {target}"))?;
            ensure!(
                !target.is_empty()
                    && target
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte)),
                "unsupported target name {target}"
            );
            release
                .targets
                .insert(format!("{sha256}.{target}"), (length, sha256.to_owned()));
            ensure!(release.targets.len() <= MAX_TARGETS, "too many targets");
        }
        release.metadata.insert(name, bytes);
    }
    Ok(release)
}

/// The release a served tree currently holds, if it is readable.
fn served_release(web: &Path) -> Option<Release> {
    let timestamp = fs::read(web.join("metadata/timestamp.json")).ok()?;
    let runtime = tokio::runtime::Builder::new_current_thread().build().ok()?;
    let mut release = runtime
        .block_on(walk(&timestamp, |name, limit| async move {
            read_optional(&web.join(name), limit)
        }))
        .ok()?;
    // Include packs and standalone targets listed by the served objects index.
    let idx_suffix = format!(".{INDEX_TARGET}");
    let idx_entry = release
        .targets
        .iter()
        .find(|(name, _)| name.ends_with(&idx_suffix))
        .map(|(name, (len, sha256))| (name.clone(), *len, sha256.clone()));
    if let Some((idx_file, idx_len, idx_sha256)) = idx_entry
        && let Ok(index) =
            read_verified_index(&web.join("targets").join(&idx_file), idx_len, &idx_sha256)
    {
        for (served_name, len, sha256) in index.served_files() {
            release.targets.insert(served_name, (len, sha256));
        }
    }
    Some(release)
}

/// The stamp of a served target that can be reused: it is the file verified
/// before, unchanged since, or its length and digest match.
fn intact(
    path: &Path,
    name: &str,
    length: u64,
    sha256: &str,
    verified: &Verified,
) -> Result<Option<Stamp>> {
    let Some((file, metadata)) = open_served(path)? else {
        return Ok(None);
    };
    let intact = metadata.len() == length
        && (verified.holds(name, &metadata)
            || digest_reader(std::io::Read::take(file, length))? == sha256);
    Ok(intact.then(|| Stamp::of(&metadata)))
}

/// Update a replica of `source` at `output`. Returns a summary line.
pub(crate) fn replicate(source: &str, tuf_root: &Path, output: &Path) -> Result<String> {
    let anchor = read_tuf_root(tuf_root)?;
    let name = output
        .file_name()
        .context("expected a web root directory")?
        .to_owned();
    let parent = fs::canonicalize(
        output
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new(".")),
    )?;
    let web = parent.join(&name);
    ensure!(web != Path::new("/"), "use a dedicated web root");
    let _lock = lock_file(&parent.join(format!(".{}.replica.lock", name.to_string_lossy())))?;
    let record = parent.join(format!(".{}.replica-verified.json", name.to_string_lossy()));
    let (source, _source_lock) = Source::open(source)?;
    if let Source::Local(path) = &source {
        ensure!(
            !path.starts_with(&web) && !web.starts_with(path),
            "use separate source and replica directories"
        );
    }
    let runtime = crate::transport::runtime()?;

    let served_timestamp = read_optional(&web.join("metadata/timestamp.json"), TIMESTAMP_LIMIT)?;
    let served_version = served_timestamp.as_ref().and_then(|bytes| {
        let version =
            parse(bytes, "timestamp.json").and_then(|document| version_of(&document, "timestamp"));
        if let Err(error) = &version {
            eprintln!("Warning: the served replica's timestamp is unreadable: {error:#}");
        }
        version.ok()
    });
    let timestamp = runtime.block_on(async {
        source
            .read("metadata/timestamp.json", TIMESTAMP_LIMIT)
            .await?
            .context("the source has no metadata/timestamp.json; is it a deployed CPS web root?")
    })?;
    let version = version_of(&parse(&timestamp, "timestamp.json")?, "timestamp")?;
    if let Some(served) = served_version {
        ensure!(
            version >= served,
            "the source serves timestamp version {version}, older than the replica's {served}"
        );
        ensure!(
            version > served || served_timestamp.as_ref() == Some(&timestamp),
            "the source reused timestamp version {version} with different contents"
        );
        // Nothing changed upstream: leave the served tree, and the previous
        // release it keeps, alone if it still verifies. Otherwise rebuild it.
        if version == served {
            match runtime.block_on(check_served(&anchor, &web, &Verified::read(&record))) {
                Ok(()) => {
                    return Ok(format!(
                        "The replica at {} already serves TUF timestamp version {version} from {}",
                        web.display(),
                        source.describe()
                    ));
                }
                Err(error) => {
                    eprintln!("Warning: repairing the served replica: {error:#}");
                }
            }
        }
    }

    let stage = tempfile::Builder::new()
        .prefix(".cps-replica.")
        .tempdir_in(&parent)?;
    let batch = Batch::new(stage.path())?;
    let tree = stage.path().join("tree");
    for directory in ["", "metadata", "targets"] {
        create_public_dir(&tree.join(directory))?;
    }
    let served = served_release(&web);
    let verified = Verified::read(&record);
    let (summary, checked) = runtime.block_on(async {
        let release = walk(&timestamp, |name, limit| {
            let source = &source;
            async move { source.read(&name, limit).await }
        })
        .await?;
        // Clients walk the root history from the version they trust.
        let mut roots = Vec::new();
        for version in 1..=TUF_LIMITS.max_root_updates + 1 {
            let file = format!("{version}.root.json");
            match source.read(&format!("metadata/{file}"), ROOT_LIMIT).await? {
                Some(bytes) => roots.push((file, bytes)),
                None => break,
            }
        }
        ensure!(!roots.is_empty(), "the source serves no 1.root.json");

        for (file, bytes) in roots
            .iter()
            .map(|(file, bytes)| (file, bytes))
            .chain(&release.metadata)
        {
            write_public(&tree.join("metadata").join(file), bytes)?;
        }
        write_public(&tree.join("metadata/timestamp.json"), &timestamp)?;

        // Verify the staged metadata from the TUF root, as a new client
        // would, before copying any target it lists.
        let mut targets = verify(&anchor, &tree, stage.path())
            .await
            .context("verifying the staged replica")?;
        let summary = format!(
            "Replicated TUF timestamp version {} from {} to {}",
            targets.timestamp,
            source.describe(),
            web.display(),
        );
        let targets_dir = tree.join("targets");
        let mut pre_checked = Vec::new();
        let mut pre_fetched = 0usize;
        if let Some((idx_file, idx_len, idx_sha256)) = targets.index_file.clone() {
            let existing = web.join("targets").join(&idx_file);
            if let Some(stamp) = intact(&existing, &idx_file, idx_len, &idx_sha256, &verified)? {
                link_or_copy(&existing, &targets_dir.join(&idx_file))?;
                pre_checked.push((idx_file.clone(), stamp));
            } else {
                let spec = (idx_len, idx_sha256.clone());
                source.copy_all(&tree, &[(&idx_file, &spec)]).await?;
                let metadata = targets_dir.join(&idx_file).symlink_metadata()?;
                pre_checked.push((idx_file.clone(), Stamp::of(&metadata)));
                pre_fetched += 1;
            }
            let index = read_verified_index(&targets_dir.join(&idx_file), idx_len, &idx_sha256)
                .context("decoding verified mirror object index for replication")?;
            targets.files.remove(&idx_file);
            for (served_name, len, sha256) in index.served_files() {
                targets.files.insert(served_name, (len, sha256));
                ensure!(targets.files.len() <= MAX_TARGETS, "too many targets");
            }
        }
        let files: Vec<_> = targets.files.iter().collect();
        let reused = parallel::map(&files, |(file, (length, sha256))| {
            let existing = web.join("targets").join(file);
            // A damaged served file is fetched again rather than carried forward.
            let intact = intact(&existing, file, *length, sha256, &verified)?;
            if intact.is_some() {
                link_or_copy(&existing, &targets_dir.join(file))?;
            }
            Ok(intact)
        })?;
        let (mut checked, mut wanted) = (pre_checked, Vec::new());
        for (target, stamp) in files.into_iter().zip(reused) {
            match stamp {
                Some(stamp) => checked.push((target.0.clone(), stamp)),
                None => wanted.push(target),
            }
        }
        let fetched = pre_fetched + wanted.len();
        source.copy_all(&tree, &wanted).await?;
        for (file, _) in wanted {
            let metadata = targets_dir.join(file).symlink_metadata()?;
            checked.push((file.clone(), Stamp::of(&metadata)));
        }
        keep_previous(&web, &tree, served.as_ref(), &release)?;
        if let Some(descriptor) = build_descriptor(&anchor, &tree, &targets)? {
            write_public(&tree.join(DESCRIPTOR), &descriptor)?;
        }
        let summary = format!(
            "{summary}: {fetched} new targets, valid until {}",
            targets.expires
        );
        anyhow::Ok((summary, checked))
    })?;

    // Make the populated tree durable before clients can see it.
    batch.sync()?;
    let directory = File::open(&parent)?;
    let staged = Path::new(stage.path().file_name().context("missing stage name")?).join("tree");
    if web.exists() {
        renameat_with(
            &directory,
            &staged,
            &directory,
            &name,
            RenameFlags::EXCHANGE,
        )?;
        directory.sync_all()?;
        // Wait for local readers of the old tree, such as a downstream replica, to finish.
        let old = File::open(&tree)?;
        flock(&old, FlockOperation::LockExclusive)?;
    } else {
        renameat_with(
            &directory,
            &staged,
            &directory,
            &name,
            RenameFlags::NOREPLACE,
        )?;
        directory.sync_all()?;
    }
    File::open(stage.path())?.sync_all()?;
    // The swap is done. Removing the old tree drops hard links to the files
    // both releases share, which changes them, so record them after that.
    // Without the record, the next run only hashes again.
    let recorded = stage
        .close()
        .map_err(anyhow::Error::from)
        .and_then(|()| Verified::record(&record, &web.join("targets"), [], checked));
    if let Err(error) = recorded {
        eprintln!("Warning: recording the verified targets: {error:#}");
    }
    Ok(summary)
}

/// The targets of a release whose metadata verified against the TUF root.
struct VerifiedTargets {
    timestamp: u64,
    expires: String,
    /// Target files, by consistent-snapshot name, with length and SHA-256.
    files: BTreeMap<String, (u64, String)>,
    publisher_file: Option<String>,
    trust_root_file: Option<String>,
    /// Verified `objects.index.zst` consistent-snapshot file, length, and SHA-256.
    index_file: Option<(String, u64, String)>,
}

/// Build `publisher.json` exclusively from the replica's trusted TUF root
/// anchor and the TUF-verified `publisher` and `trust-root.json` targets.
fn build_descriptor(
    anchor: &[u8],
    tree: &Path,
    targets: &VerifiedTargets,
) -> Result<Option<Vec<u8>>> {
    let (Some(publisher_file), Some(trust_root_file)) =
        (&targets.publisher_file, &targets.trust_root_file)
    else {
        return Ok(None);
    };
    let publisher = String::from_utf8(read_limited(
        File::open(tree.join("targets").join(publisher_file))?,
        64,
    )?)
    .context("invalid verified publisher target")?;
    let publisher = publisher.trim_end_matches('\n');
    validate_publisher(publisher)?;
    let trust_root = read_limited(
        File::open(tree.join("targets").join(trust_root_file))?,
        TRUST_ROOT_LIMIT,
    )?;
    let bytes = Descriptor::new(publisher.to_owned(), anchor, &trust_root).to_bytes()?;
    ensure!(
        bytes.len() as u64 <= DESCRIPTOR_LIMIT,
        "generated {DESCRIPTOR} exceeds {DESCRIPTOR_LIMIT} bytes"
    );
    Ok(Some(bytes))
}

/// Verify the metadata of the web root `tree` from `anchor`, as a new client
/// would, and list the target files its signed roles require.
async fn verify(anchor: &[u8], tree: &Path, scratch: &Path) -> Result<VerifiedTargets> {
    let datastore = tempfile::tempdir_in(scratch)?;
    let metadata = File::open(tree.join("metadata"))?;
    let targets = File::open(tree.join("targets"))?;
    let verified = RepositoryLoader::new(&anchor, fd_url(&metadata)?, fd_url(&targets)?)
        .limits(TUF_LIMITS)
        .datastore(datastore.path())
        .load()
        .await?;
    let mut files = BTreeMap::new();
    let mut publisher_file = None;
    let mut trust_root_file = None;
    let mut index_file = None;
    for (name, target) in verified.all_targets() {
        let name = name.raw();
        ensure!(
            !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte)),
            "unsupported target name {name}"
        );
        let sha256 = hex::encode(target.hashes.sha256.as_ref());
        let file = format!("{sha256}.{name}");
        if name == PUBLISHER_NAME_TARGET {
            publisher_file = Some(file.clone());
        } else if name == TRUST_ROOT_TARGET {
            trust_root_file = Some(file.clone());
        } else if name == INDEX_TARGET {
            ensure!(
                target.length <= INDEX_LIMIT,
                "signed mirror object index exceeds {INDEX_LIMIT} bytes"
            );
            index_file = Some((file.clone(), target.length, sha256.clone()));
        }
        files.insert(file, (target.length, sha256));
        ensure!(files.len() <= MAX_TARGETS, "too many targets");
    }
    Ok(VerifiedTargets {
        timestamp: verified.timestamp().signed.version.get(),
        expires: verified.timestamp().signed.expires.to_string(),
        files,
        publisher_file,
        trust_root_file,
        index_file,
    })
}

/// Open a served `objects.index.zst` without following symlinks, verify the
/// exact bytes read against its TUF-signed length and SHA-256, and decode it.
fn read_verified_index(
    path: &Path,
    expected_len: u64,
    expected_sha256: &str,
) -> Result<MirrorIndex> {
    let (file, _) = open_served(path)?
        .with_context(|| format!("target {} is missing or damaged", path.display()))?;
    let bytes = read_limited(file, INDEX_LIMIT)?;
    ensure!(
        bytes.len() as u64 == expected_len && crate::model::digest(&bytes) == expected_sha256,
        "target {} does not match its signed length and digest",
        path.display()
    );
    MirrorIndex::decode(&bytes)
}

/// Check that the served tree still verifies from `anchor`, is unexpired,
/// and holds every target its release lists, intact.
async fn check_served(anchor: &[u8], web: &Path, verified: &Verified) -> Result<()> {
    let scratch = tempfile::tempdir()?;
    let mut targets = verify(anchor, web, scratch.path()).await?;
    if let Some((idx_file, idx_len, idx_sha256)) = targets.index_file.clone() {
        let idx_path = web.join("targets").join(&idx_file);
        ensure!(
            intact(&idx_path, &idx_file, idx_len, &idx_sha256, verified)?.is_some(),
            "target {idx_file} is missing or damaged"
        );
        let index = read_verified_index(&idx_path, idx_len, &idx_sha256)?;
        for (served_name, len, sha256) in index.served_files() {
            targets.files.insert(served_name, (len, sha256));
            ensure!(targets.files.len() <= MAX_TARGETS, "too many targets");
        }
    }
    let files: Vec<_> = targets.files.iter().collect();
    parallel::map(&files, |(file, (length, sha256))| {
        let path = web.join("targets").join(file);
        ensure!(
            intact(&path, file, *length, sha256, verified)?.is_some(),
            "target {file} is missing or damaged"
        );
        Ok(())
    })?;
    let expected = build_descriptor(anchor, web, &targets)?;
    ensure!(
        read_optional(&web.join(DESCRIPTOR), DESCRIPTOR_LIMIT)? == expected,
        "{DESCRIPTOR} is missing or differs from the verified targets"
    );
    Ok(())
}

/// Keep the previous release's files for clients that loaded it before the swap.
///
/// When the source publishes a new release, the previous one is the served
/// release. When it only re-signs the timestamp of the served release, the
/// previous one is still the release the served tree already keeps, so every
/// served file is carried forward.
fn keep_previous(
    web: &Path,
    tree: &Path,
    served: Option<&Release>,
    release: &Release,
) -> Result<()> {
    let Some(served) = served else {
        return Ok(());
    };
    let kept = if served.snapshot == release.snapshot {
        let mut kept = BTreeSet::new();
        for directory in ["metadata", "targets"] {
            for entry in fs::read_dir(web.join(directory))? {
                let entry = entry?;
                if entry.file_name() != "timestamp.json" && entry.file_type()?.is_file() {
                    kept.insert(Path::new(directory).join(entry.file_name()));
                }
            }
        }
        kept
    } else {
        served
            .metadata
            .keys()
            .map(|file| Path::new("metadata").join(file))
            .chain(
                served
                    .targets
                    .keys()
                    .map(|file| Path::new("targets").join(file)),
            )
            .collect()
    };
    for file in kept {
        let destination = tree.join(&file);
        if !destination.exists() && web.join(&file).is_file() {
            link_or_copy(&web.join(&file), &destination)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unverified_metadata_is_bounded_before_any_target_is_scheduled() -> Result<()> {
        let timestamp = br#"{"signed":{"version":1,"meta":{"snapshot.json":{"version":1}}}}"#;
        let snapshot = |roles: usize| {
            let meta: serde_json::Map<_, _> = (0..roles)
                .map(|role| {
                    (
                        format!("role{role}.json"),
                        serde_json::json!({"version": 1}),
                    )
                })
                .collect();
            serde_json::to_vec(&serde_json::json!({"signed": {"meta": meta}})).unwrap()
        };
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let read_all = |roles: usize| {
            let snapshot = snapshot(roles);
            runtime.block_on(walk(timestamp, move |name, _| {
                let snapshot = snapshot.clone();
                async move {
                    Ok(Some(if name == "metadata/1.snapshot.json" {
                        snapshot
                    } else {
                        br#"{"signed":{"targets":{}}}"#.to_vec()
                    }))
                }
            }))
        };
        assert_eq!(read_all(MAX_ROLES)?.metadata.len(), MAX_ROLES + 1);
        let error = read_all(MAX_ROLES + 1).err().expect("too many roles");
        assert!(format!("{error:#}").contains("at most 32"), "{error:#}");
        Ok(())
    }
}
