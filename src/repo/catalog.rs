use super::{BuildEvidence, CatalogCheckpoint, CatalogEntry};
use crate::{
    kdl_format::publish_policy,
    model::{Node, validate_name, validate_publisher},
    parallel,
};
use std::sync::{Arc, OnceLock};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};

use super::{
    CATALOG_LIMIT, CATALOG_ROOT_LIMIT, Catalog, CatalogPin, FILE_INDEX_LIMIT, FILE_INDEX_OBJECTS,
    Layout, MANIFEST_LIMIT, Published, ReleaseProfile, SHARD_LIMIT, SHARD_OBJECTS, Snapshot,
    keys::trust::{self, Freshness},
    load_manifest, prepare_objects, read_current, read_object, read_trust_root,
    shards::{self},
    write_atomic,
};
use crate::{
    attestation::ATTESTATION_LIMIT,
    model::{Dependency, PackageSpec, Track, Version, VersionConstraint, digest, validate_digest},
};

pub(crate) fn read_catalog(
    repo: &Path,
    hash: &str,
    publisher: &str,
    key: &[u8],
) -> Result<Catalog> {
    read_catalog_with_freshness(repo, hash, publisher, key, Freshness::Pinned)
}

/// Read the repository's current catalog, whose trust root must be unexpired.
pub(crate) fn read_current_catalog(
    repo: &Path,
    publisher: &str,
    key: &[u8],
) -> Result<(Catalog, String)> {
    let hash = read_current(repo)?;
    let catalog = read_catalog_with_freshness(repo, &hash, publisher, key, Freshness::Current)?;
    Ok((catalog, hash))
}

/// Read a catalog a mirror advertises as current, whose trust root must be
/// unexpired. `key` is the client's pinned trust root.
pub(crate) fn read_fresh_catalog(
    repo: &Path,
    hash: &str,
    publisher: &str,
    key: &[u8],
) -> Result<Catalog> {
    read_catalog_with_freshness(repo, hash, publisher, key, Freshness::Current)
}

/// The trust root version the repository's current catalog is signed under,
/// verified against the client's pinned trust root without loading shards.
/// It may have expired.
pub(crate) fn current_trust_root(
    repo: &Path,
    publisher: &str,
    key: &[u8],
) -> Result<trust::TrustRoot> {
    let hash = read_current(repo)?;
    let catalog = read_root(repo, &hash, publisher, key, Freshness::Pinned)?;
    Ok(catalog.trust.verify(publisher)?.current().clone())
}

/// The track that replaces the track of the repository's current catalog,
/// once the publisher ends it. The trust root may have expired.
pub(crate) fn current_end_of_life(
    repo: &Path,
    publisher: &str,
    key: &[u8],
) -> Result<Option<Track>> {
    let hash = read_current(repo)?;
    Ok(read_root(repo, &hash, publisher, key, Freshness::Pinned)?.end_of_life)
}

pub(super) fn read_catalog_with_freshness(
    repo: &Path,
    hash: &str,
    publisher: &str,
    key: &[u8],
    freshness: Freshness,
) -> Result<Catalog> {
    let mut catalog = read_root(repo, hash, publisher, key, freshness)?;
    catalog.load_all(repo)?;
    Ok(catalog)
}

/// Read only the signed root of a catalog; no shard records are loaded.
pub(super) fn read_root(
    repo: &Path,
    hash: &str,
    publisher: &str,
    key: &[u8],
    freshness: Freshness,
) -> Result<Catalog> {
    let bytes = read_object(repo, "catalogs", hash, CATALOG_ROOT_LIMIT)?;
    decode_root(&bytes, hash, publisher, key, freshness)
}

fn root_shards(repo: &Path, hash: &str) -> Result<BTreeMap<String, String>> {
    let bytes = read_object(repo, "catalogs", hash, CATALOG_ROOT_LIMIT)?;
    Ok(shards::Root::decode(&shards::open(&bytes)?.payload)?.shards)
}

/// The metadata objects a stored catalog root commits to, besides itself:
/// its shards and, when enabled, their file indexes.
pub(crate) fn catalog_objects(repo: &Path, hash: &str) -> Result<Vec<(&'static str, String, u64)>> {
    let mut objects = Vec::new();
    for shard in root_shards(repo, hash)?.into_values() {
        if let Some(index) = shards::read_shard(repo, &shard)?.file_index.clone() {
            objects.push((FILE_INDEX_OBJECTS, index, FILE_INDEX_LIMIT));
        }
        objects.push((SHARD_OBJECTS, shard, SHARD_LIMIT));
    }
    Ok(objects)
}

/// The shard digests a stored catalog root commits to.
pub(crate) fn catalog_shards(repo: &Path, hash: &str) -> Result<Vec<String>> {
    Ok(root_shards(repo, hash)?.into_values().collect())
}

/// A self-contained archive of a catalog: its root and every shard.
pub(crate) fn catalog_bytes(repo: &Path, hash: &str) -> Result<Vec<u8>> {
    let root = read_object(repo, "catalogs", hash, CATALOG_ROOT_LIMIT)?;
    let shards = shards::Root::decode(&shards::open(&root)?.payload)?
        .shards
        .into_values()
        .map(|shard| read_object(repo, SHARD_OBJECTS, &shard, SHARD_LIMIT))
        .collect::<Result<Vec<_>>>()?;
    let archive = shards::pack_archive(&root, shards.iter().map(Vec::as_slice))?;
    ensure!(
        archive.len() as u64 <= CATALOG_LIMIT,
        "catalog archive exceeds {CATALOG_LIMIT} bytes"
    );
    Ok(archive)
}

/// The catalog identity of an archive produced by [`catalog_bytes`].
pub(crate) fn archived_catalog_hash(bytes: &[u8]) -> Result<String> {
    Ok(digest(&shards::archive_root(bytes)?))
}

pub(crate) fn export_locked_repository(
    publisher: &crate::image::Publisher,
    hash: &str,
    packages: &[&Published],
    blobs: &BTreeMap<&str, &Node>,
    destination: &Path,
) -> Result<()> {
    let catalog = read_catalog(&publisher.repo, hash, &publisher.name, &publisher.key)?;
    fs::create_dir(destination)?;
    prepare_objects(destination)?;
    for package in packages {
        catalog.check_installed(package)?;
    }
    // Later plans can read any manifest of the pinned catalog, but only the
    // locked selection needs attestations and payloads to provision this image.
    let manifests = catalog
        .entries
        .values()
        .map(CatalogEntry::manifest_digest)
        .collect::<BTreeSet<_>>();
    let attestations = packages
        .iter()
        .filter_map(|package| catalog.attestations.get(&package.manifest.id()))
        .collect::<BTreeSet<_>>();
    let mut objects = vec![
        ("manifests", manifests, MANIFEST_LIMIT),
        (
            "attestations",
            attestations.into_iter().map(String::as_str).collect(),
            ATTESTATION_LIMIT,
        ),
    ];
    let metadata = catalog_objects(&publisher.repo, hash)?;
    for kind in [SHARD_OBJECTS, FILE_INDEX_OBJECTS] {
        let limit = if kind == SHARD_OBJECTS {
            SHARD_LIMIT
        } else {
            FILE_INDEX_LIMIT
        };
        let hashes = metadata
            .iter()
            .filter(|(object, _, _)| *object == kind)
            .map(|(_, hash, _)| hash.as_str())
            .collect();
        objects.push((kind, hashes, limit));
    }
    for (kind, hashes, limit) in objects {
        for digest in hashes {
            let content = read_object(&publisher.repo, kind, digest, limit)?;
            write_atomic(&destination.join(kind).join(digest), &content, true)?;
        }
    }
    let blobs_dir = destination.join("blobs");
    if !blobs.is_empty() {
        let store = crate::repo::release::pack_cache::PayloadStore::open(&publisher.repo)?;
        let items: Vec<(&str, &Node)> = blobs
            .iter()
            .map(|(&digest, &node)| (digest, node))
            .collect();
        store.stage_blobs(&items, &blobs_dir, |temp, digest| {
            temp.as_file().sync_all()?;
            temp.persist_noclobber(blobs_dir.join(digest))?;
            Ok(())
        })?;
    }
    File::open(&blobs_dir)?.sync_all()?;
    let root = read_object(&publisher.repo, "catalogs", hash, CATALOG_ROOT_LIMIT)?;
    write_atomic(&destination.join("catalogs").join(hash), &root, true)?;
    Ok(())
}

/// Verify a signed root and its root-level policy. Shards load separately.
fn decode_root(
    bytes: &[u8],
    hash: &str,
    publisher: &str,
    key: &[u8],
    freshness: Freshness,
) -> Result<Catalog> {
    let opened = shards::open(bytes)?;
    let root = shards::Root::decode(&opened.payload)?;
    ensure!(
        root.publisher == publisher,
        "unexpected publisher {}",
        root.publisher
    );
    let verified = trust::verify(publisher, &root.trust, key, freshness)
        .with_context(|| format!("checking the trust root of catalog {hash}"))?;
    opened.verify(&verified, hash)?;
    let catalog = Catalog {
        publisher: root.publisher,
        track: root.track,
        end_of_life: root.end_of_life,
        entries: BTreeMap::new(),
        file_index: root.file_index,
        attestations: BTreeMap::new(),
        attestations_required: root.attestations_required,
        toolchains_verified: root.toolchains_verified,
        build_inputs: BTreeMap::new(),
        reproducibility: BTreeMap::new(),
        source_archives_required: root.source_archives_required,
        withdrawals: BTreeMap::new(),
        retired: BTreeMap::new(),
        pruned_through: root.pruned_through,
        sequence: root.sequence,
        profiles_required: root.profiles_required,
        obsoletions: BTreeMap::new(),
        renames: root.renames,
        trust: root.trust,
        trust_keys: verified.keys(),
        trust_genesis: verified.genesis().to_owned(),
        release_profiles: root.release_profiles,
        layout: Layout {
            committed: root.shards,
            loaded: BTreeMap::new(),
        },
    };
    ensure!(
        catalog.release_profiles.is_empty() || catalog.profiles_required,
        "signed composition profiles require the publishing gate"
    );
    ensure!(
        !catalog.source_archives_required || catalog.attestations_required,
        "source archive protection requires signed build evidence"
    );
    ensure!(
        !catalog.toolchains_verified || catalog.attestations_required,
        "toolchain verification requires signed build evidence"
    );
    catalog.validate_profile_build_trust()?;
    for (name, profile) in &catalog.release_profiles {
        validate_name(name).context("invalid signed profile name")?;
        validate_publisher(&profile.architecture).context("invalid signed profile architecture")?;
        ensure!(
            !(profile.elf_symbol_versions || profile.elf_require_declarations)
                || !profile.elf_library_dirs.is_empty(),
            "ELF checking policy requires library directories"
        );
        if !profile.elf_library_dirs.is_empty() {
            publish_policy::validate_elf_dirs(&profile.architecture, &profile.elf_library_dirs)?;
        }
        crate::model::validate_policy(&profile.facets, &BTreeMap::new())
            .context("invalid signed profile facets")?;
        for facet in &profile.facet_overrides {
            crate::model::validate_facet_pattern(facet)
                .context("invalid signed profile facet override")?;
        }
        let mut publishers = BTreeSet::from([publisher]);
        for pin in &profile.companions {
            validate_publisher(&pin.publisher)?;
            validate_digest(&pin.sha256)?;
            let lineage = pin
                .lineage
                .as_ref()
                .context("missing signed companion lineage")?;
            validate_digest(&lineage.trust_root_sha256)?;
            ensure!(lineage.sequence > 0, "invalid signed companion sequence");
            ensure!(
                publishers.insert(pin.publisher.as_str()),
                "duplicate publisher {} in signed profile {name}",
                pin.publisher
            );
        }
        for advisory in &profile.advisories {
            advisory
                .validate()
                .with_context(|| format!("invalid signed advisory in profile {name}"))?;
        }
    }
    Ok(catalog)
}

pub(crate) fn read_verified_catalog(
    repo: &Path,
    publisher: &str,
    key: &[u8],
    pinned: Option<&str>,
) -> Result<(Catalog, String)> {
    read_pinned_or_current(repo, publisher, key, pinned)
}

pub(crate) fn load_catalog_packages(repo: &Path, catalog: &mut Catalog) -> Result<Vec<Published>> {
    catalog.load_all(repo)?;
    read_packages(repo, catalog)
}

/// Read the manifest of every loaded catalog entry.
fn read_packages(repo: &Path, catalog: &Catalog) -> Result<Vec<Published>> {
    map_packages(repo, &catalog.publisher, &catalog.entries, Ok)
}

/// Bounded concurrency for parallel manifest reading so large manifests (up to
/// 32 MiB) do not exhaust memory on high-core machines.
const MANIFEST_READERS: usize = 8;

/// Read the manifest of every entry, and keep only what `extract` returns.
pub(super) fn map_packages<R: Send>(
    repo: &Path,
    publisher: &str,
    entries: &BTreeMap<String, CatalogEntry>,
    extract: impl Fn(Published) -> Result<R> + Sync,
) -> Result<Vec<R>> {
    let dir = crate::io_util::RepoDir::open(repo)?;
    let entries: Vec<_> = entries.iter().collect();
    parallel::map_on(MANIFEST_READERS, &entries, |(id, entry)| {
        extract(super::read_package_from(&dir, publisher, id, entry)?)
    })
}

pub(crate) fn snapshot(
    repo: &Path,
    publisher: &str,
    key: &[u8],
    pinned: Option<&str>,
) -> Result<Snapshot> {
    let (catalog, hash) = read_pinned_or_current(repo, publisher, key, pinned)?;
    catalog_snapshot(repo, catalog, &hash)
}

fn read_pinned_or_current(
    repo: &Path,
    publisher: &str,
    key: &[u8],
    pinned: Option<&str>,
) -> Result<(Catalog, String)> {
    match pinned {
        Some(hash) => Ok((read_catalog(repo, hash, publisher, key)?, hash.to_owned())),
        None => read_current_catalog(repo, publisher, key),
    }
}

/// Read every manifest of a catalog. Planning uses [`candidates`] instead.
pub(super) fn catalog_snapshot(repo: &Path, mut catalog: Catalog, hash: &str) -> Result<Snapshot> {
    let rename_targets = catalog.rename_targets()?;
    let builds = catalog.take_build_evidence(hash)?;
    let packages = read_packages(repo, &catalog)?;
    Ok(Snapshot {
        packages,
        builds,
        obsoletions: catalog.obsoletions,
        rename_targets,
    })
}

/// A signed catalog prepared for planning: candidates carry their signed
/// dependency summaries, and manifests load only for selected packages.
pub(crate) struct CandidateSnapshot {
    pub sha256: String,
    pub packages: Vec<Candidate>,
    pub(crate) builds: BuildEvidence,
    withdrawn: BTreeSet<String>,
    pub(crate) obsoletions: BTreeMap<String, Version>,
    pub(crate) rename_targets: BTreeMap<String, String>,
}

impl CandidateSnapshot {
    pub(crate) fn is_withdrawn(&self, id: &str) -> bool {
        self.withdrawn.contains(id)
    }
}

pub(crate) fn candidates(
    repo: &Path,
    publisher: &str,
    key: &[u8],
    pinned: Option<&str>,
) -> Result<CandidateSnapshot> {
    let (catalog, hash) = read_pinned_or_current(repo, publisher, key, pinned)?;
    candidate_snapshot(repo, catalog, hash)
}

/// Prepare `catalog`, whose SHA-256 is `hash`, for planning; manifests load
/// lazily from `repo`.
pub(crate) fn candidate_snapshot(
    repo: &Path,
    mut catalog: Catalog,
    hash: String,
) -> Result<CandidateSnapshot> {
    let rename_targets = catalog.rename_targets()?;
    let builds = catalog.take_build_evidence(&hash)?;
    let origin = Arc::new(repo.to_owned());
    let publisher = catalog.publisher.as_str();
    let packages = catalog
        .entries
        .into_iter()
        .map(|(id, entry)| Candidate::new(&origin, publisher, &id, entry))
        .collect::<Result<_>>()?;
    Ok(CandidateSnapshot {
        sha256: hash,
        packages,
        builds,
        withdrawn: catalog
            .withdrawals
            .into_keys()
            .chain(catalog.retired.into_keys())
            .collect(),
        obsoletions: catalog.obsoletions,
        rename_targets,
    })
}

/// What the resolver reads about a package version, whether from a signed
/// catalog summary or from a manifest already in hand.
pub(crate) trait PackageInfo: Sync {
    fn sha256(&self) -> &str;
    fn publisher(&self) -> &str;
    fn name(&self) -> &str;
    fn version(&self) -> &Version;
    fn architecture(&self) -> Option<&str>;
    fn dependencies(&self) -> &[Dependency];
    fn provides(&self) -> &BTreeMap<String, Option<Version>>;
    /// The verified manifest. Catalog candidates read it on first use.
    fn load(&self) -> Result<Published>;

    fn id(&self) -> String {
        format!(
            "cps://{}/{}@{}",
            self.publisher(),
            self.name(),
            self.version()
        )
    }

    fn supports_architecture(&self, architecture: &str) -> bool {
        self.architecture()
            .is_none_or(|target| target == architecture)
    }

    fn check_architecture(&self, architecture: &str) -> Result<()> {
        if let Some(target) = self.architecture() {
            ensure!(
                target == architecture,
                "{} targets architecture {target}, expected {architecture}",
                self.id()
            );
        }
        Ok(())
    }

    fn provides_capability(&self, name: &str, constraint: &VersionConstraint) -> bool {
        self.provides()
            .get(name)
            .is_some_and(|version| constraint.matches_provided(version.as_ref()))
    }
}

impl PackageInfo for Published {
    fn sha256(&self) -> &str {
        &self.sha256
    }
    fn supports_architecture(&self, architecture: &str) -> bool {
        self.manifest.supports_architecture(architecture)
    }
    fn publisher(&self) -> &str {
        &self.manifest.publisher
    }
    fn name(&self) -> &str {
        &self.manifest.name
    }
    fn version(&self) -> &Version {
        &self.manifest.version
    }
    fn architecture(&self) -> Option<&str> {
        self.manifest.architecture.as_deref()
    }
    fn dependencies(&self) -> &[Dependency] {
        &self.manifest.dependency
    }
    fn provides(&self) -> &BTreeMap<String, Option<Version>> {
        &self.manifest.provides
    }
    fn load(&self) -> Result<Published> {
        Ok(self.clone())
    }
}

impl<T: PackageInfo + ?Sized> PackageInfo for &T {
    fn sha256(&self) -> &str {
        (**self).sha256()
    }
    fn publisher(&self) -> &str {
        (**self).publisher()
    }
    fn name(&self) -> &str {
        (**self).name()
    }
    fn version(&self) -> &Version {
        (**self).version()
    }
    fn architecture(&self) -> Option<&str> {
        (**self).architecture()
    }
    fn dependencies(&self) -> &[Dependency] {
        (**self).dependencies()
    }
    fn provides(&self) -> &BTreeMap<String, Option<Version>> {
        (**self).provides()
    }
    fn load(&self) -> Result<Published> {
        (**self).load()
    }
}

/// A package version offered by a signed catalog.
#[derive(Clone)]
pub(crate) struct Candidate {
    pub sha256: String,
    pub manifest: ManifestSummary,
    repo: Arc<PathBuf>,
    loaded: Arc<OnceLock<Published>>,
}

/// The identity of a catalog candidate and its signed catalog record.
#[derive(Clone)]
pub(crate) struct ManifestSummary {
    pub publisher: String,
    pub name: String,
    pub version: Version,
    entry: CatalogEntry,
}

impl ManifestSummary {
    pub(crate) fn id(&self) -> String {
        format!("cps://{}/{}@{}", self.publisher, self.name, self.version)
    }
}

impl Candidate {
    fn new(repo: &Arc<PathBuf>, publisher: &str, id: &str, entry: CatalogEntry) -> Result<Self> {
        let spec = PackageSpec::parse(id)?;
        let version = spec
            .version
            .with_context(|| format!("catalog entry {id} has no version"))?;
        Ok(Self {
            sha256: entry.manifest_digest().to_owned(),
            manifest: ManifestSummary {
                publisher: publisher.to_owned(),
                name: spec.name.to_owned(),
                version,
                entry,
            },
            repo: repo.clone(),
            loaded: Arc::default(),
        })
    }
}

impl PackageInfo for Candidate {
    fn sha256(&self) -> &str {
        &self.sha256
    }
    fn publisher(&self) -> &str {
        &self.manifest.publisher
    }
    fn name(&self) -> &str {
        &self.manifest.name
    }
    fn version(&self) -> &Version {
        &self.manifest.version
    }
    fn architecture(&self) -> Option<&str> {
        self.manifest.entry.architecture()
    }
    fn dependencies(&self) -> &[Dependency] {
        self.manifest.entry.dependencies()
    }
    fn provides(&self) -> &BTreeMap<String, Option<Version>> {
        self.manifest.entry.provides()
    }
    fn load(&self) -> Result<Published> {
        if let Some(published) = self.loaded.get() {
            return Ok(published.clone());
        }
        let id = self.manifest.id();
        let published = read_package(&self.repo, self.publisher(), &id, &self.manifest.entry)
            .with_context(|| format!("reading manifest for {id}"))?;
        Ok(self.loaded.get_or_init(|| published).clone())
    }
}

pub(crate) struct CatalogIndex {
    pub entries: BTreeMap<String, CatalogEntry>,
    pub obsoletions: BTreeMap<String, Version>,
    pub checkpoint: CatalogCheckpoint,
    /// Per-shard file indexes, when the publisher signs one.
    pub file_index: Option<Vec<String>>,
}

pub(crate) fn catalog_index(
    repo: &Path,
    publisher: &str,
    key: &[u8],
    pin: Option<&CatalogPin>,
) -> Result<CatalogIndex> {
    let (catalog, hash) = read_selected_catalog(repo, publisher, key, pin)?;
    Ok(CatalogIndex::new(catalog, hash))
}

impl CatalogIndex {
    /// The index of `catalog`, whose SHA-256 is `hash`.
    pub(crate) fn new(catalog: Catalog, hash: String) -> Self {
        let file_index = catalog.file_index.then(|| catalog.file_indexes());
        let checkpoint = catalog.checkpoint(hash);
        Self {
            entries: catalog.entries,
            obsoletions: catalog.obsoletions,
            file_index,
            checkpoint,
        }
    }
}

pub(crate) fn read_selected_catalog(
    repo: &Path,
    publisher: &str,
    key: &[u8],
    pin: Option<&CatalogPin>,
) -> Result<(Catalog, String)> {
    if let Some(pin) = pin {
        return Ok((pin.read(repo, publisher, key)?, pin.sha256.clone()));
    }
    read_current_catalog(repo, publisher, key)
}

pub(crate) fn release_profile(
    repo: &Path,
    publisher: &str,
    key: &[u8],
    pin: Option<&str>,
    name: &str,
) -> Result<(CatalogCheckpoint, ReleaseProfile)> {
    let (mut catalog, hash) = read_pinned_or_current(repo, publisher, key, pin)?;
    let profile = take_profile(&mut catalog, &hash, name)?;
    Ok((catalog.checkpoint(hash), profile))
}

/// Verify a self-contained catalog archive from [`catalog_bytes`].
pub(crate) fn decode_archived_catalog(
    bytes: &[u8],
    hash: &str,
    publisher: &str,
    key: &[u8],
) -> Result<Catalog> {
    let (root, parts) = shards::unpack_archive(bytes, CATALOG_LIMIT)?;
    ensure!(digest(&root) == hash, "archived catalog digest mismatch");
    let mut catalog = decode_root(&root, hash, publisher, key, Freshness::Pinned)?;
    let committed: Vec<_> = catalog.layout.committed.clone().into_iter().collect();
    ensure!(
        committed.len() == parts.len(),
        "archived catalog has the wrong number of shards"
    );
    for ((prefix, shard), bytes) in committed.into_iter().zip(parts) {
        ensure!(
            digest(&bytes) == shard,
            "archived catalog shard digest mismatch"
        );
        catalog.load_shards([prefix], |hash| shards::decode_shard(&bytes, hash))?;
    }
    catalog.validate_complete()?;
    Ok(catalog)
}

pub(crate) fn take_profile(
    catalog: &mut Catalog,
    hash: &str,
    name: &str,
) -> Result<ReleaseProfile> {
    catalog.release_profiles.remove(name).with_context(|| {
        format!(
            "catalog {hash} for {} has no signed release profile {name}",
            catalog.publisher
        )
    })
}

pub(crate) fn list_obsoletions(repo: &Path, publisher: &str, key: &Path) -> Result<Vec<String>> {
    let index = catalog_index(repo, publisher, &read_trust_root(key)?, None)?;
    Ok(index
        .obsoletions
        .into_iter()
        .map(|(name, version)| format!("cps://{publisher}/{name}@{version}"))
        .collect())
}

pub(crate) fn read_package(
    repo: &Path,
    publisher: &str,
    id: &str,
    entry: &CatalogEntry,
) -> Result<Published> {
    let package = load_manifest(repo, entry.manifest_digest().to_owned())?;
    ensure!(
        package.manifest.id() == id && package.manifest.publisher == publisher,
        "manifest identity mismatch for {id}"
    );
    entry.check_manifest(&package.manifest)?;
    Ok(package)
}
