use super::{
    Contents, DOWNLOADS, Hashing, catalog_payloads, copy_buffered, release_blobs, retained_catalogs,
};
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, HashMap, btree_map::Entry},
    fs::{File, OpenOptions},
    io::{self, Read},
    path::{Path, PathBuf},
};

use super::client::{SIGNED_MIRRORS_LIMIT, check_signed_list};
use crate::repo::write_atomic;
use anyhow::{Context, Result, ensure};
use rustix::fs::{RenameFlags, renameat_with};
use tempfile::TempDir;

use crate::{
    attestation::ATTESTATION_LIMIT,
    model::{validate_digest, validate_publisher},
    parallel,
    repo::{
        Batch, CATALOG_ROOT_LIMIT, Catalog, FILE_INDEX_OBJECTS, MANIFEST_LIMIT, Root,
        SHARD_OBJECTS, catalog_snapshot, lock_repo, path_present, read_catalog,
        read_current_catalog, read_limited, read_package, read_trust_root, rebuild, source_archive,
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

use web_files::open_served;

pub(crate) use web_files::{Stamp, Verified};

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
const PAYLOADS: &str = "blobs";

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
    .map(|(hash, _)| hash)
}

/// Export as `export_with_retained` does, but leave out the files that a web
/// root already serves intact. Returns the catalog and every target checked,
/// whether it was exported or is still served.
pub(crate) fn export_for_web_root(
    repo: &Path,
    publisher: &str,
    trust_key: &Path,
    output: &Path,
    retained: &[String],
    served: Served,
) -> Result<(String, CheckedTargets)> {
    export_targets(
        repo,
        publisher,
        trust_key,
        output,
        ExportSelection::Current(retained),
        ExportOptions {
            served,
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
    .map(|(hash, _)| hash)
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
    .map(|(hash, _)| hash)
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
    .map(|(hash, _)| hash)
}

enum ExportSelection<'a> {
    Current(&'a [String]),
    Archive(&'a str),
}

#[derive(Default)]
struct ExportOptions<'a> {
    include_sources: bool,
    delta_from: &'a [String],
    /// What a web root already serves.
    served: Served,
}

/// A target whose contents an export checked.
pub(crate) struct CheckedTarget {
    pub length: u64,
    pub sha256: String,
    /// The served file that holds it, and its stamp when it was checked,
    /// unless the export wrote it.
    pub served: Option<(PathBuf, Stamp)>,
}

/// Checked targets by name.
pub(crate) type CheckedTargets = HashMap<String, CheckedTarget>;

fn export_targets(
    repo: &Path,
    publisher: &str,
    trust_key: &Path,
    output: &Path,
    selection: ExportSelection<'_>,
    options: ExportOptions<'_>,
) -> Result<(String, CheckedTargets)> {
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
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let stage = TempDir::new_in(parent)?;
    let batch = Batch::new(stage.path())?;
    let mut objects = BTreeMap::new();
    for pin in &retained {
        let previous = read_catalog(repo, pin, publisher, key)?;
        previous
            .check_successor(&catalog)
            .with_context(|| format!("checking retained catalog {pin} against current {hash}"))?;
        let reached = release_objects(repo, previous, pin, false)?;
        merge_objects(&mut objects, reached.into_values())?;
    }
    let include_sources = options.include_sources || catalog.source_archives_required;
    let reached = release_objects(repo, catalog, &hash, include_sources)?;
    merge_objects(&mut objects, reached.into_values())?;
    let mut objects: Vec<_> = objects.into_values().collect();
    // One long object started last would leave the other threads idle.
    objects.sort_by_key(|object| Reverse(object.length));
    let exporter = Exporter {
        repo,
        output: stage.path(),
        served: options.served,
    };
    let targets = parallel::map(&objects, |object| exporter.export(object))?
        .into_iter()
        .collect();
    if !options.delta_from.is_empty() {
        let pins = retained_catalogs(options.delta_from.iter().map(String::as_str), &hash)
            .context("checking delta base catalog pins")?;
        let current = read_catalog(repo, &hash, publisher, key)?;
        let release = catalog_snapshot(repo, current.clone(), &hash)?;
        let mut seen = BTreeSet::new();
        for pin in pins {
            let previous = read_catalog(repo, pin, publisher, key)?;
            previous
                .check_successor(&current)
                .with_context(|| format!("checking delta base catalog {pin}"))?;
            let previous = catalog_snapshot(repo, previous, pin)?;
            delta::export(
                &Root::open(repo)?,
                stage.path(),
                &previous,
                &release,
                &mut seen,
            )?;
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

    batch.sync()?;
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
    Ok((hash, targets))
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
        ensure!(self.accepts(size), "corrupt object {}", self.name());
        self.check_reader(file)
    }

    fn check_reader(&self, reader: impl Read) -> Result<()> {
        let mut reader = Hashing::new(reader.take(self.limit.saturating_add(1)));
        copy_buffered(&mut reader, &mut io::sink())?;
        self.check_contents(reader)?;
        Ok(())
    }

    /// Check everything that was read through `contents`; returns its length.
    fn check_contents<R>(&self, contents: Hashing<R>) -> Result<u64> {
        let Contents { length, sha256 } = contents.finish();
        ensure!(
            self.accepts(length) && sha256 == self.hash,
            "corrupt object {}",
            self.name()
        );
        Ok(length)
    }

    fn accepts(&self, size: u64) -> bool {
        size <= self.limit && self.length.is_none_or(|length| size == length)
    }
}

/// The files a web root serves. Deployments reuse unchanged ones instead of
/// copying and compressing the whole repository again. The web root is not
/// trusted, so contents are checked unless the publisher's private record
/// shows that they are the very files it checked before, unchanged since.
#[derive(Default)]
pub(crate) struct Served {
    targets: PathBuf,
    /// The `SHA256.TARGET` file name of each target.
    names: HashMap<String, String>,
    verified: Verified,
}

impl Served {
    /// List a `targets` directory, whose files are named `SHA256.TARGET`.
    pub(crate) fn read(targets: &Path, verified: Verified) -> Result<Self> {
        let mut names = HashMap::new();
        if targets.try_exists()? {
            for entry in std::fs::read_dir(targets)? {
                let entry = entry?;
                if entry.file_type()?.is_file()
                    && let Ok(name) = entry.file_name().into_string()
                    && let Some((_, target)) = name.split_once('.')
                {
                    names.insert(target.to_owned(), name);
                }
            }
        }
        Ok(Self {
            targets: targets.to_owned(),
            names,
            verified,
        })
    }

    /// The served file for `target`, if it was verified before or `check`
    /// accepts its contents.
    fn find(
        &self,
        target: &str,
        check: impl FnOnce(&mut Hashing<File>, u64) -> Result<()>,
    ) -> Option<CheckedTarget> {
        let name = self.names.get(target)?;
        let sha256 = name.split_once('.')?.0;
        let path = self.targets.join(name);
        let (file, metadata) = open_served(&path).ok()??;
        if !self.verified.holds(name, &metadata) {
            let mut file = Hashing::new(file);
            check(&mut file, metadata.len()).ok()?;
            io::copy(&mut file, &mut io::sink()).ok()?;
            let contents = file.finish();
            if contents.length != metadata.len() || contents.sha256 != sha256 {
                return None;
            }
        }
        Some(CheckedTarget {
            length: metadata.len(),
            sha256: sha256.to_owned(),
            served: Some((path, Stamp::of(&metadata))),
        })
    }
}

/// Every object the catalog `hash` reaches, each one once, with its archived
/// sources if `include_sources`.
fn release_objects(
    repo: &Path,
    mut catalog: Catalog,
    hash: &str,
    include_sources: bool,
) -> Result<BTreeMap<String, Reachable>> {
    catalog.rename_targets()?;
    let mut objects = vec![Reachable::new("catalogs", hash, CATALOG_ROOT_LIMIT)];
    for (kind, hash, limit) in catalog.metadata_objects() {
        objects.push(Reachable::new(kind, &hash, limit));
    }
    for entry in catalog.entries.values() {
        objects.push(Reachable::new(
            "manifests",
            entry.manifest_digest(),
            MANIFEST_LIMIT,
        ));
    }
    objects.extend(
        catalog_payloads(repo, &catalog.publisher, &catalog.entries)?
            .iter()
            .map(|(hash, length)| Reachable::exact(PAYLOADS, hash, *length)),
    );
    for hash in catalog.take_build_evidence(hash)?.attestations.values() {
        objects.push(Reachable::new("attestations", hash, ATTESTATION_LIMIT));
    }
    for inputs in catalog.build_inputs.values() {
        for (hash, limit) in inputs.objects() {
            objects.push(Reachable::new(rebuild::OBJECTS, hash, limit));
        }
    }
    if include_sources {
        objects.extend(source_objects(repo, &catalog.build_inputs)?);
    }
    // Packages of one build share its inputs, sources, and attestation.
    let mut reached = BTreeMap::new();
    merge_objects(&mut reached, objects)?;
    Ok(reached)
}

/// The source files a catalog says it archives for its builds.
fn source_objects(
    repo: &Path,
    build_inputs: &BTreeMap<String, rebuild::Digests>,
) -> Result<Vec<Reachable>> {
    let archived: Vec<_> = build_inputs
        .values()
        .filter(|inputs| inputs.sources_archived)
        .collect();
    let pins = parallel::map(&archived, |inputs| {
        source_archive::archived_pins(repo, inputs)
    })?;
    Ok(pins
        .iter()
        .flatten()
        .map(|pin| Reachable::exact(source_archive::OBJECTS, &pin.sha256, pin.size))
        .collect())
}

/// Add the objects of another catalog to those already reached.
fn merge_objects(
    reached: &mut BTreeMap<String, Reachable>,
    more: impl IntoIterator<Item = Reachable>,
) -> Result<()> {
    for object in more {
        let name = object.name();
        match reached.entry(name) {
            Entry::Vacant(entry) => {
                entry.insert(object);
            }
            Entry::Occupied(mut entry) => {
                let known = entry.get_mut();
                ensure!(
                    known.length.is_none()
                        || object.length.is_none()
                        || known.length == object.length,
                    "conflicting object length for {}",
                    object.name()
                );
                known.length = known.length.or(object.length);
                known.limit = known.limit.min(object.limit);
            }
        }
    }
    Ok(())
}

/// Writes targets to a flat directory. Nothing is flushed to disk here: the
/// whole directory is, once, before anything names it.
struct Exporter<'a> {
    repo: &'a Path,
    output: &'a Path,
    served: Served,
}

impl Exporter<'_> {
    /// Export one object unless it is served, and return its target name.
    fn export(&self, object: &Reachable) -> Result<(String, CheckedTarget)> {
        let raw = format!("{}-{}", object.kind, object.hash);
        let served = |target: &str| {
            self.served
                .find(target, |file, _| object.check_reader(file))
        };
        if object.kind == PAYLOADS {
            let length = object.length.context("payload without a signed length")?;
            let compressed = compressed_payload_name(&object.hash);
            if let Some(target) = self.served.find(&compressed, |file, size| {
                ensure!(size < length, "oversized payload");
                check_compressed_payload(file, &object.hash, length)
            }) {
                return Ok((compressed, target));
            }
            // A payload is served raw only if compressing it did not help.
            if let Some(target) = served(&raw) {
                return Ok((raw, target));
            }
            if let Some(target) = self.compress(object, &compressed, length)? {
                return Ok((compressed, target));
            }
        } else if let Some(target) = served(&raw) {
            return Ok((raw, target));
        }
        let target = self.copy(object, &raw)?;
        Ok((raw, target))
    }

    fn create(&self, target: &str) -> Result<File> {
        Ok(OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(self.output.join(target))?)
    }

    fn open(&self, object: &Reachable) -> Result<Hashing<io::Take<File>>> {
        let file = Root::open(self.repo)?.file(&object.name())?;
        Ok(Hashing::new(file.take(object.limit.saturating_add(1))))
    }

    /// Compress a payload while checking it, unless that saves nothing.
    fn compress(
        &self,
        object: &Reachable,
        target: &str,
        length: u64,
    ) -> Result<Option<CheckedTarget>> {
        let mut source = self.open(object)?;
        let output = Hashing::new(self.create(target)?);
        let mut encoder = zstd::stream::write::Encoder::new(output, PAYLOAD_ZSTD_LEVEL)?;
        encoder.window_log(PAYLOAD_ZSTD_WINDOW_LOG)?;
        encoder.set_pledged_src_size(Some(length))?;
        let copied = copy_buffered(&mut source, &mut encoder);
        // The source is checked first: a wrong length also fails the encoder.
        object.check_contents(source)?;
        copied?;
        let compressed = encoder.finish()?.finish();
        if compressed.length >= length {
            std::fs::remove_file(self.output.join(target))?;
            return Ok(None);
        }
        Ok(Some(CheckedTarget {
            length: compressed.length,
            sha256: compressed.sha256,
            served: None,
        }))
    }

    fn copy(&self, object: &Reachable, target: &str) -> Result<CheckedTarget> {
        let mut source = self.open(object)?;
        copy_buffered(&mut source, &mut self.create(target)?)?;
        let length = object.check_contents(source)?;
        Ok(CheckedTarget {
            length,
            sha256: object.hash.clone(),
            served: None,
        })
    }
}

/// Open one object and check its size and digest.
fn check_object(repo: &Path, object: &Reachable) -> Result<()> {
    object.check(
        Root::open(repo)?
            .file(&object.name())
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
    let objects: Vec<_> = release_objects(source, catalog, hash, true)?
        .into_values()
        .collect();
    for kind in objects
        .iter()
        .map(|object| object.kind)
        .collect::<BTreeSet<_>>()
    {
        std::fs::create_dir_all(repo.join(kind))?;
    }
    parallel::map(&objects, |object| {
        check_object(source, object)?;
        let name = object.name();
        let destination = repo.join(&name);
        if path_present(&destination)? {
            return Ok(());
        }
        match std::fs::hard_link(source.join(&name), &destination) {
            Ok(()) => return Ok(()),
            // Copying over a link would empty the source's own object.
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return Ok(()),
            Err(_) => {}
        }
        std::fs::copy(source.join(&name), &destination)
            .with_context(|| format!("copying object {name}"))?;
        Ok(())
    })?;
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
    let mut objects: Vec<_> = release_objects(repo, catalog, &hash, true)?
        .into_values()
        .collect();
    objects.sort_by_key(|object| Reverse(object.length));
    parallel::map(&objects, |object| check_object(repo, object))?;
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
    for object in release_objects(repo, catalog, hash, true)?.into_values() {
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

    let batch = Batch::new(repo)?;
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
        batch.sync()?;
    }
    Ok(GcReport {
        catalog: current_hash,
        removed_by_kind,
        objects,
        bytes,
    })
}
