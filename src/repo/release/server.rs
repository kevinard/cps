use super::{release_blobs, retained_catalogs};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs::{File, OpenOptions},
    io::{Read, Seek},
    path::{Path, PathBuf},
};

use super::client::{SIGNED_MIRRORS_LIMIT, check_signed_list};
use crate::repo::write_atomic;
use anyhow::{Context, Result, ensure};
use rustix::fs::{RenameFlags, renameat_with};
use tempfile::TempDir;

use crate::{
    attestation::ATTESTATION_LIMIT,
    model::{digest_reader, validate_digest, validate_publisher},
    repo::{
        CATALOG_ROOT_LIMIT, Catalog, FILE_INDEX_OBJECTS, MANIFEST_LIMIT, Root, SHARD_OBJECTS,
        Snapshot, catalog_snapshot, lock_repo, path_present, read_catalog, read_current_catalog,
        read_limited, read_package, read_trust_root, rebuild, source_archive, sync_objects,
    },
};

use super::{
    ARCHIVE, DESCRIPTOR, DESCRIPTOR_LIMIT, PAYLOAD_ZSTD_WINDOW_LOG, PUBLISHER_NAME_TARGET,
    RETAINED, ROLE_LIMIT, ROOT_LIMIT, TIMESTAMP_LIMIT, TRUST_ROOT_TARGET, TUF_LIMITS,
    client::{
        Mirror, MirrorSources, SIGNED_MIRRORS_TARGET, SyncRequest, SyncTarget,
        check_compressed_payload, mirror_base, sync_release,
    },
    compressed_payload_name, delta, read_tuf_root,
};

mod deploy;
mod provision;
mod replica;
mod sign;
mod web_config;
mod web_files;

pub(crate) use deploy::{Lifetimes, Publication, deploy_mirror, parse_lifetime, refresh_mirror};
pub(crate) use provision::init_publisher;
pub(crate) use replica::replicate;
pub(crate) use sign::{RefreshMetadata, ReleaseKeys, SignExport, refresh_metadata, sign_export};
pub(crate) use web_config::{Mount, WebConfig, WebServer, nginx_config};

#[derive(Debug, serde::Deserialize, serde::Serialize)]
pub(super) struct Descriptor {
    pub schema_version: u32,
    pub kind: String,
    pub publisher: String,
    pub tuf_root: String,
    pub trust_root: String,
}

impl Descriptor {
    pub(super) fn new(publisher: String, tuf_root: &[u8], trust_root: &[u8]) -> Self {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        Self {
            schema_version: 1,
            kind: "publisher-bootstrap".to_owned(),
            publisher,
            tuf_root: STANDARD.encode(tuf_root),
            trust_root: STANDARD.encode(trust_root),
        }
    }

    pub(super) fn to_bytes(&self) -> Result<Vec<u8>> {
        let mut bytes = serde_json::to_vec_pretty(self)?;
        bytes.push(b'\n');
        Ok(bytes)
    }
}

const PAYLOAD_ZSTD_LEVEL: i32 = 3;

/// Export the signed catalog and its reachable objects as a tree of TUF targets.
#[cfg(test)]
pub(crate) fn export(
    repo: &Path,
    publisher: &str,
    trust_key: &Path,
    output: &Path,
) -> Result<String> {
    export_with_retained(repo, publisher, trust_key, output, &[])
}

/// Include retained signed catalogs and their objects in the current TUF target set.
pub(crate) fn export_with_retained(
    repo: &Path,
    publisher: &str,
    trust_key: &Path,
    output: &Path,
    retained: &[String],
) -> Result<String> {
    export_targets(
        repo,
        publisher,
        trust_key,
        output,
        ExportSelection::Current(retained),
        ExportOptions::default(),
    )
}

/// Export as `export_with_retained` does, reusing the unchanged files that a
/// web root already serves from its `targets` directory.
pub(crate) fn export_for_web_root(
    repo: &Path,
    publisher: &str,
    trust_key: &Path,
    output: &Path,
    retained: &[String],
    served: &Path,
) -> Result<String> {
    export_targets(
        repo,
        publisher,
        trust_key,
        output,
        ExportSelection::Current(retained),
        ExportOptions {
            served: Some(served),
            ..ExportOptions::default()
        },
    )
}

/// Also include large source targets attached to the signed catalog.
pub(crate) fn export_with_sources(
    repo: &Path,
    publisher: &str,
    trust_key: &Path,
    output: &Path,
    retained: &[String],
) -> Result<String> {
    export_targets(
        repo,
        publisher,
        trust_key,
        output,
        ExportSelection::Current(retained),
        ExportOptions {
            include_sources: true,
            ..ExportOptions::default()
        },
    )
}

/// Include optional payload patches based on earlier signed catalogs.
pub(crate) fn export_with_deltas(
    repo: &Path,
    publisher: &str,
    trust_key: &Path,
    output: &Path,
    retained: &[String],
    include_sources: bool,
    delta_from: &[String],
) -> Result<String> {
    export_targets(
        repo,
        publisher,
        trust_key,
        output,
        ExportSelection::Current(retained),
        ExportOptions {
            include_sources,
            delta_from,
            ..ExportOptions::default()
        },
    )
}

/// Export a pinned catalog to a separate archive target set without a live pointer.
pub(crate) fn export_archive(
    repo: &Path,
    publisher: &str,
    trust_key: &Path,
    output: &Path,
    pin: &str,
    include_sources: bool,
) -> Result<String> {
    export_targets(
        repo,
        publisher,
        trust_key,
        output,
        ExportSelection::Archive(pin),
        ExportOptions {
            include_sources,
            ..ExportOptions::default()
        },
    )
}

enum ExportSelection<'a> {
    Current(&'a [String]),
    Archive(&'a str),
}

#[derive(Default)]
struct ExportOptions<'a> {
    include_sources: bool,
    delta_from: &'a [String],
    /// The `targets` directory of a web root whose unchanged files to reuse.
    served: Option<&'a Path>,
}

fn export_targets(
    repo: &Path,
    publisher: &str,
    trust_key: &Path,
    output: &Path,
    selection: ExportSelection<'_>,
    options: ExportOptions<'_>,
) -> Result<String> {
    let served = options
        .served
        .map(Served::read)
        .transpose()?
        .unwrap_or_default();
    let key = &read_trust_root(trust_key)?;
    let (catalog, current) = read_current_catalog(repo, publisher, key)?;
    let trust_root = catalog.latest_trust_root()?;
    let (pointer, hash, catalog, retained) = match selection {
        ExportSelection::Current(retained) => {
            let pins = retained_catalogs(retained.iter().map(String::as_str), &current)?;
            ("current", current, catalog, pins)
        }
        ExportSelection::Archive(pin) => {
            let archived = if pin == current {
                catalog
            } else {
                let archived = read_catalog(repo, pin, publisher, key)?;
                archived.check_successor(&catalog).with_context(|| {
                    format!("checking archive catalog {pin} against current {current}")
                })?;
                archived
            };
            (ARCHIVE, pin.to_owned(), archived, BTreeSet::new())
        }
    };
    let root = Root::open(repo)?;
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let stage = TempDir::new_in(parent)?;
    let mut blobs = BTreeMap::new();
    for pin in &retained {
        let previous = read_catalog(repo, pin, publisher, key)?;
        previous
            .check_successor(&catalog)
            .with_context(|| format!("checking retained catalog {pin} against current {hash}"))?;
        let release = catalog_snapshot(repo, previous, (*pin).to_owned())?;
        export_catalog(&root, stage.path(), &served, &release, &mut blobs)?;
    }
    let include_sources = options.include_sources || catalog.source_archives_required;
    let release = catalog_snapshot(repo, catalog, hash.clone())?;
    export_catalog(&root, stage.path(), &served, &release, &mut blobs)?;
    for (hash, length) in blobs {
        export_payload(&root, stage.path(), &served, &hash, length)?;
    }
    if !options.delta_from.is_empty() {
        let pins = retained_catalogs(options.delta_from.iter().map(String::as_str), &hash)
            .context("checking delta base catalog pins")?;
        let current = read_catalog(repo, &hash, publisher, key)?;
        let mut seen = BTreeSet::new();
        for pin in pins {
            let previous = read_catalog(repo, pin, publisher, key)?;
            previous
                .check_successor(&current)
                .with_context(|| format!("checking delta base catalog {pin}"))?;
            let previous = catalog_snapshot(repo, previous, pin.to_owned())?;
            delta::export(&root, stage.path(), &previous, &release, &mut seen)?;
        }
    }
    if include_sources {
        for object in source_objects(repo, &release)? {
            export_object(&root, stage.path(), &served, &object)?;
        }
    }
    if !retained.is_empty() {
        let mut document = String::new();
        for pin in retained {
            document.push_str(pin);
            document.push('\n');
        }
        write_atomic(&stage.path().join(RETAINED), document.as_bytes(), false)?;
    }
    if pointer == "current" {
        write_atomic(
            &stage.path().join(PUBLISHER_NAME_TARGET),
            publisher.as_bytes(),
            false,
        )?;
        write_atomic(&stage.path().join(TRUST_ROOT_TARGET), &trust_root, false)?;
    }
    write_atomic(
        &stage.path().join(pointer),
        format!("{hash}\n").as_bytes(),
        false,
    )?;

    let directory = File::open(parent)?;
    renameat_with(
        &directory,
        stage
            .path()
            .file_name()
            .context("missing export staging name")?,
        &directory,
        output.file_name().context("missing export name")?,
        RenameFlags::NOREPLACE,
    )?;
    directory.sync_all()?;
    Ok(hash)
}

/// Add the publisher's signed mirror list to an export of the current catalog.
pub(crate) fn export_mirror_list(output: &Path, list: &Path) -> Result<()> {
    let bytes = read_limited(File::open(list)?, SIGNED_MIRRORS_LIMIT)
        .with_context(|| format!("reading mirror list {}", list.display()))?;
    check_signed_list(&bytes)?;
    ensure!(
        path_present(&output.join("current"))?,
        "only an export of the current catalog carries a mirror list"
    );
    write_atomic(&output.join(SIGNED_MIRRORS_TARGET), &bytes, true)
}

/// One object a signed catalog reaches: its object directory, digest, size
/// limit, and exact length where the catalog signs one.
struct Reachable {
    kind: &'static str,
    hash: String,
    limit: u64,
    length: Option<u64>,
}

impl Reachable {
    fn new(kind: &'static str, hash: &str, limit: u64) -> Self {
        Self {
            kind,
            hash: hash.to_owned(),
            limit,
            length: None,
        }
    }

    fn exact(kind: &'static str, hash: &str, length: u64) -> Self {
        Self {
            kind,
            hash: hash.to_owned(),
            limit: length,
            length: Some(length),
        }
    }

    fn name(&self) -> String {
        format!("{}/{}", self.kind, self.hash)
    }

    /// Check the size and digest of a copy of this object.
    fn check(&self, file: File) -> Result<()> {
        let size = file.metadata()?.len();
        ensure!(
            size <= self.limit
                && self.length.is_none_or(|length| size == length)
                && digest_reader(&mut file.take(self.limit))? == self.hash,
            "corrupt object {}",
            self.name()
        );
        Ok(())
    }
}

/// The files a web root serves, by target name. Deployments link unchanged ones
/// instead of copying and compressing the whole repository again. The web root
/// is not trusted, so contents are checked before reuse.
#[derive(Default)]
struct Served(HashMap<String, PathBuf>);

impl Served {
    /// List a `targets` directory, whose files are named `SHA256.TARGET`.
    fn read(targets: &Path) -> Result<Self> {
        let mut served = HashMap::new();
        if targets.try_exists()? {
            for entry in std::fs::read_dir(targets)? {
                let entry = entry?;
                if entry.file_type()?.is_file()
                    && let Some((_, target)) = entry
                        .file_name()
                        .to_str()
                        .and_then(|name| name.split_once('.'))
                {
                    served.insert(target.to_owned(), entry.path());
                }
            }
        }
        Ok(Self(served))
    }

    /// Link a served target to `destination` if `check` accepts its contents.
    fn reuse(
        &self,
        target: &str,
        destination: &Path,
        check: impl FnOnce(File) -> Result<()>,
    ) -> bool {
        self.0.get(target).is_some_and(|path| {
            File::open(path).is_ok_and(|file| check(file).is_ok())
                && std::fs::hard_link(path, destination).is_ok()
        })
    }
}

/// Every object `release` reaches except payloads and archived sources.
/// Payloads go into `blobs`, shared across catalogs, because export
/// compresses them separately.
fn catalog_objects(
    release: &Snapshot,
    blobs: &mut BTreeMap<String, u64>,
) -> Result<Vec<Reachable>> {
    let mut objects = vec![Reachable::new(
        "catalogs",
        &release.sha256,
        CATALOG_ROOT_LIMIT,
    )];
    for (kind, hash, limit) in &release.metadata {
        objects.push(Reachable::new(kind, hash, *limit));
    }
    for package in &release.packages {
        objects.push(Reachable::new("manifests", &package.sha256, MANIFEST_LIMIT));
    }
    for (hash, length) in release_blobs(&release.packages)? {
        let saved = blobs.entry(hash.to_owned()).or_insert(length);
        ensure!(*saved == length, "conflicting payload lengths for {hash}");
    }
    for hash in release.builds.attestations.values() {
        objects.push(Reachable::new("attestations", hash, ATTESTATION_LIMIT));
    }
    for inputs in release.build_inputs.values() {
        for (hash, limit) in inputs.objects() {
            objects.push(Reachable::new(rebuild::OBJECTS, hash, limit));
        }
    }
    Ok(objects)
}

/// The source files a catalog says it archives for its builds.
fn source_objects(repo: &Path, release: &Snapshot) -> Result<Vec<Reachable>> {
    let mut objects = Vec::new();
    for inputs in release
        .build_inputs
        .values()
        .filter(|inputs| inputs.sources_archived)
    {
        for pin in source_archive::archived_pins(repo, inputs)? {
            objects.push(Reachable::exact(
                source_archive::OBJECTS,
                &pin.sha256,
                pin.size,
            ));
        }
    }
    Ok(objects)
}

fn export_catalog(
    root: &Root,
    output: &Path,
    served: &Served,
    release: &Snapshot,
    blobs: &mut BTreeMap<String, u64>,
) -> Result<()> {
    for object in catalog_objects(release, blobs)? {
        export_object(root, output, served, &object)?;
    }
    Ok(())
}

fn export_payload(
    root: &Root,
    output: &Path,
    served: &Served,
    hash: &str,
    length: u64,
) -> Result<()> {
    let object = Reachable::exact("blobs", hash, length);
    let raw_name = format!("blobs-{hash}");
    let raw_path = output.join(&raw_name);
    let compressed_name = compressed_payload_name(hash);
    let compressed_path = output.join(&compressed_name);
    // A served payload is raw only if compressing it did not help.
    if served.reuse(&compressed_name, &compressed_path, |file| {
        ensure!(file.metadata()?.len() < length, "oversized payload");
        check_compressed_payload(file, hash, length)
    }) || served.reuse(&raw_name, &raw_path, |file| object.check(file))
    {
        return Ok(());
    }
    export_object(root, output, served, &object)?;
    let compressed = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&compressed_path)?;
    let mut encoder = zstd::stream::write::Encoder::new(compressed, PAYLOAD_ZSTD_LEVEL)?;
    encoder.window_log(PAYLOAD_ZSTD_WINDOW_LOG)?;
    encoder.set_pledged_src_size(Some(length))?;
    std::io::copy(&mut File::open(&raw_path)?, &mut encoder)?;
    let compressed = encoder.finish()?;
    if compressed.metadata()?.len() < length {
        compressed.sync_all()?;
        std::fs::remove_file(raw_path)?;
    } else {
        std::fs::remove_file(compressed_path)?;
    }
    Ok(())
}

fn export_object(root: &Root, output: &Path, served: &Served, object: &Reachable) -> Result<()> {
    let name = object.name();
    let target = format!("{}-{}", object.kind, object.hash);
    let destination = output.join(&target);
    if path_present(&destination)? {
        let size = std::fs::metadata(destination)?.len();
        ensure!(
            size <= object.limit && object.length.is_none_or(|length| size == length),
            "conflicting object length for {name}"
        );
        return Ok(());
    }
    if served.reuse(&target, &destination, |file| object.check(file)) {
        return Ok(());
    }
    let source = root.file(&name)?;
    let mut dest = OpenOptions::new()
        .create_new(true)
        .write(true)
        .read(true)
        .open(destination)?;
    let copied = std::io::copy(&mut source.take(object.limit.saturating_add(1)), &mut dest)?;
    dest.rewind()?;
    ensure!(
        copied <= object.limit
            && object.length.is_none_or(|length| copied == length)
            && digest_reader(&mut dest)? == object.hash,
        "corrupt object {name}"
    );
    dest.sync_all()?;
    Ok(())
}

/// What `verify_objects` checked.
/// Every object the catalog `hash` reaches, payloads and archived sources
/// included.
fn reachable_objects(repo: &Path, catalog: Catalog, hash: &str) -> Result<Vec<Reachable>> {
    let release = catalog_snapshot(repo, catalog, hash.to_owned())?;
    let mut blobs = BTreeMap::new();
    let mut objects = catalog_objects(&release, &mut blobs)?;
    objects.extend(
        blobs
            .iter()
            .map(|(hash, length)| Reachable::exact("blobs", hash, *length)),
    );
    objects.extend(source_objects(repo, &release)?);
    Ok(objects)
}

/// Open one object and check its size and digest.
fn check_object(root: &Root, object: &Reachable) -> Result<()> {
    object.check(
        root.file(&object.name())
            .with_context(|| format!("missing object {}", object.name()))?,
    )
}

/// Copy every object the catalog `hash` of `source` reaches into `repo`,
/// checking each one, as the start of a new track. Objects are hard links
/// where both repositories share a file system: they are immutable.
pub(crate) fn copy_catalog_objects(
    source: &Path,
    repo: &Path,
    catalog: Catalog,
    hash: &str,
) -> Result<usize> {
    let objects = reachable_objects(source, catalog, hash)?;
    let root = Root::open(source)?;
    for object in &objects {
        check_object(&root, object)?;
        let name = object.name();
        let destination = repo.join(&name);
        if path_present(&destination)? {
            continue;
        }
        std::fs::create_dir_all(repo.join(object.kind))?;
        if std::fs::hard_link(source.join(&name), &destination).is_err() {
            std::fs::copy(source.join(&name), &destination)
                .with_context(|| format!("copying object {name}"))?;
        }
    }
    Ok(objects.len())
}

#[derive(Debug)]
pub(crate) struct ObjectCheck {
    pub(crate) catalog: String,
    pub(crate) objects: usize,
    pub(crate) rebuild_inputs: usize,
}

/// Check that every object the current catalog, or the pinned one, reaches is
/// present and intact, including payloads and archived sources, and that each
/// archived set of rebuild inputs authenticates against its attestation.
pub(crate) fn verify_objects(
    repo: &Path,
    publisher: &str,
    trust_key: &Path,
    pin: Option<&str>,
) -> Result<ObjectCheck> {
    let key = read_trust_root(trust_key)?;
    let (catalog, hash) = match pin {
        Some(pin) => (read_catalog(repo, pin, publisher, &key)?, pin.to_owned()),
        None => read_current_catalog(repo, publisher, &key)?,
    };
    for id in catalog.build_inputs.keys() {
        rebuild::read_archived(repo, &catalog, id)
            .with_context(|| format!("checking the archived rebuild inputs of {id}"))?;
    }
    let rebuild_inputs = catalog.build_inputs.len();
    let objects = reachable_objects(repo, catalog, &hash)?;
    let root = Root::open(repo)?;
    for object in &objects {
        check_object(&root, object)?;
    }
    Ok(ObjectCheck {
        catalog: hash,
        objects: objects.len(),
        rebuild_inputs,
    })
}

const GC_OBJECT_DIRS: &[&str] = &[
    "catalogs",
    SHARD_OBJECTS,
    "manifests",
    "blobs",
    "attestations",
    FILE_INDEX_OBJECTS,
    rebuild::OBJECTS,
    source_archive::OBJECTS,
];

/// Summary of a publisher repository garbage-collection pass.
#[derive(Debug)]
pub(crate) struct GcReport {
    pub(crate) catalog: String,
    pub(crate) removed_by_kind: BTreeMap<&'static str, usize>,
    pub(crate) objects: usize,
    pub(crate) bytes: u64,
}

fn mark_catalog_objects(
    repo: &Path,
    catalog: Catalog,
    hash: &str,
    live: &mut BTreeSet<(&'static str, String)>,
) -> Result<()> {
    for (id, record) in &catalog.withdrawals {
        let digest = record.manifest.manifest_digest().to_owned();
        let manifest_path = repo.join("manifests").join(&digest);
        live.insert(("manifests", digest));
        if path_present(&manifest_path)? {
            let package = read_package(repo, &catalog.publisher, id, &record.manifest)?;
            for (blob, _) in release_blobs([&package])? {
                live.insert(("blobs", blob.to_owned()));
            }
        }
    }
    for object in reachable_objects(repo, catalog, hash)? {
        live.insert((object.kind, object.hash));
    }
    Ok(())
}

/// Remove unreachable content-addressed objects from a publisher repository.
///
/// Keeps every object reached by the current signed catalog (including
/// manifests and payloads of unpruned withdrawals) and any explicitly kept
/// historical catalogs. With `dry_run`, reports what would be removed without
/// deleting files.
pub(crate) fn gc_repository(
    repo: &Path,
    publisher: &str,
    trust_key: &Path,
    keep_catalogs: &[String],
    dry_run: bool,
) -> Result<GcReport> {
    validate_publisher(publisher)?;
    ensure!(
        !path_present(&repo.join(".tuf"))?,
        "use `cps repo prune-cache` to prune a TUF mirror cache"
    );
    let key = read_trust_root(trust_key)?;
    let _lock = lock_repo(repo)?;
    let (current_catalog, current_hash) = read_current_catalog(repo, publisher, &key)?;

    let mut live = BTreeSet::new();
    let mut kept_pins = BTreeSet::new();
    for pin in keep_catalogs {
        validate_digest(pin)?;
        if pin != &current_hash && kept_pins.insert(pin.as_str()) {
            let historical = read_catalog(repo, pin, publisher, &key)?;
            historical
                .check_successor(&current_catalog)
                .with_context(|| {
                    format!("checking kept catalog {pin} against current {current_hash}")
                })?;
            mark_catalog_objects(repo, historical, pin, &mut live)?;
        }
    }
    mark_catalog_objects(repo, current_catalog, &current_hash, &mut live)?;

    let mut removed_by_kind = BTreeMap::new();
    let mut objects = 0usize;
    let mut bytes = 0u64;
    for &kind in GC_OBJECT_DIRS {
        let dir = repo.join(kind);
        if !path_present(&dir)? {
            continue;
        }
        let mut removed = 0usize;
        for entry in std::fs::read_dir(&dir)
            .with_context(|| format!("reading repository directory {}", dir.display()))?
        {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if validate_digest(&name).is_err() || live.contains(&(kind, name)) {
                continue;
            }
            bytes = bytes.saturating_add(entry.metadata()?.len());
            if !dry_run {
                std::fs::remove_file(entry.path()).with_context(|| {
                    format!("removing unreachable object {}", entry.path().display())
                })?;
            }
            removed += 1;
        }
        if removed > 0 {
            objects += removed;
            removed_by_kind.insert(kind, removed);
        }
    }
    if !dry_run && objects > 0 {
        sync_objects(repo)?;
    }
    Ok(GcReport {
        catalog: current_hash,
        removed_by_kind,
        objects,
        bytes,
    })
}
