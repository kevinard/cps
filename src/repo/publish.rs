use super::exact_publisher;
use super::{
    CatalogEntry, PUBLISH_POLICY, PUBLISH_POLICY_LIMIT, PUBLISH_RELEASE_LIMIT,
    read_catalog_with_freshness, read_file_index, read_key, shards,
};
mod git_snapshots;
pub(crate) mod profiles;
pub(super) mod rebuild;
pub(super) mod source_archive;
pub(crate) use git_snapshots::{assign_git_version, lock_snapshot_series};

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use rustix::fs::{Mode, OFlags, open};
use tempfile::NamedTempFile;

use super::{
    Batch, CATALOG_ROOT_LIMIT, Catalog, KeySpecs, MANIFEST_LIMIT, PublicKey, TMPFILES_LIMIT,
    keys::{
        Signers,
        trust::{self, Freshness},
    },
    lock_repo, path_present, prepare_objects, read_current, read_limited, read_object,
    read_package, read_root, store, write_atomic,
};
use crate::{
    attestation::{ATTESTATION_LIMIT, MAX_BUILDERS, VerifiedBuild, verify_bundle},
    image::root::Root,
    kdl_format::{manifest_text, parse_manifest, publish_policy, publish_release},
    model::{
        FileDigest, Manifest, PackageSpec, Track, digest, digest_reader, validate_digest,
        validate_name, validate_publisher,
    },
    parallel,
    systemd::{self, Action as SystemdAction},
};

pub(crate) struct PublishRequest<'a, Input, K: ?Sized> {
    pub repo: &'a Path,
    pub keys: &'a K,
    pub input: Input,
}

pub(crate) enum PackageInput<'a> {
    Manifests {
        proto: &'a Path,
        paths: &'a [PathBuf],
    },
    Expanded {
        proto: &'a Root,
        manifests: Vec<Manifest>,
    },
    Bundle {
        bundle: &'a Path,
        builder_key: &'a Path,
        reviewed_recipe: &'a str,
        witnesses: &'a [BuildWitness],
        source_cache: Option<&'a Path>,
    },
}

#[cfg(test)]
pub(crate) fn publish(
    repo: &Path,
    proto: &Path,
    recipe: &Path,
    key: &(impl KeySpecs + ?Sized),
) -> Result<String> {
    let mut ids = publish_packages(PublishRequest {
        repo,
        keys: key,
        input: PackageInput::Manifests {
            proto,
            paths: &[recipe.to_owned()],
        },
    })?;
    Ok(ids.remove(0))
}

/// Publish all outputs in one signed catalog update.
pub(crate) fn publish_packages(
    request: PublishRequest<'_, PackageInput<'_>, impl KeySpecs + ?Sized>,
) -> Result<Vec<String>> {
    let PublishRequest { repo, keys, input } = request;
    if let PackageInput::Manifests { paths, .. } = &input {
        ensure!(!paths.is_empty(), "publish requires at least one manifest");
    }
    let key = Publication::open(repo, keys)?;
    match input {
        PackageInput::Manifests { proto, paths } => {
            let manifests = paths
                .iter()
                .map(|path| {
                    let bytes = read_limited(File::open(path)?, MANIFEST_LIMIT)?;
                    let manifest = parse_manifest(std::str::from_utf8(&bytes)?)
                        .with_context(|| format!("parsing {}", path.display()))?;
                    manifest.validate(false)?;
                    Ok((manifest, None))
                })
                .collect::<Result<Vec<_>>>()?;
            publish_manifests(repo, &Root::open(proto)?, manifests, &key, None)
        }
        PackageInput::Expanded { proto, manifests } => publish_manifests(
            repo,
            proto,
            manifests
                .into_iter()
                .map(|manifest| (manifest, None))
                .collect(),
            &key,
            None,
        ),
        PackageInput::Bundle {
            bundle,
            builder_key,
            reviewed_recipe,
            witnesses,
            source_cache,
        } => {
            let (proto, manifests, verified) =
                verify_publication(bundle, builder_key, reviewed_recipe, witnesses, &key.keys())?;
            let source_cache = source_cache.map(Root::open).transpose()?;
            publish_manifests(
                repo,
                &proto,
                manifests
                    .into_iter()
                    .map(|manifest| (manifest, Some(&verified)))
                    .collect(),
                &key,
                source_cache.as_ref(),
            )
        }
    }
}

pub(crate) fn withdraw_package(
    repo: &Path,
    key: &(impl KeySpecs + ?Sized),
    id: &str,
) -> Result<()> {
    let publisher = exact_publisher(id)?;
    let key = Publication::open(repo, key)?;
    Root::open(repo)?;
    let _lock = lock_repo(repo)?;
    ensure!(
        !path_present(&repo.join(".tuf"))?,
        "cannot withdraw from a TUF-managed repository cache"
    );
    let current = read_current(repo)?;
    let mut catalog = publication_root(repo, publisher, &key, Some(&current))?;
    if path_present(&repo.join(PUBLISH_POLICY))? {
        catalog.load_all(repo)?;
    } else {
        catalog.load_names(repo, [PackageSpec::parse(id)?.name])?;
    }
    if catalog.withdraw(id)? {
        let policy = read_publish_policy(repo, &catalog, false)?;
        check_profiles(
            repo,
            &mut catalog,
            Some(&current),
            policy.as_ref(),
            key.anchor(),
        )?;
        write_catalog(repo, catalog, &key)?;
    }
    Ok(())
}

/// Publish a successor of the exact current catalog that carries the
/// repository's newest trust root history, signed by its catalog keys. After
/// a trust root rotation this is how clients learn of revoked keys.
pub(crate) fn resign_catalog(
    repo: &Path,
    publisher: &str,
    key: &(impl KeySpecs + ?Sized),
    base: &str,
) -> Result<String> {
    validate_publisher(publisher)?;
    validate_digest(base)?;
    let key = Publication::open(repo, key)?;
    let _lock = lock_repo(repo)?;
    let current = publication_base(repo)?.context("repository has no catalog to re-sign")?;
    ensure!(
        current == base,
        "re-signing base is stale: expected {base}, current is {current}"
    );
    // Only the root changes: every shard and file index is reused.
    let catalog = publication_root(repo, publisher, &key, Some(&current))?;
    write_catalog_document(repo, catalog, &key, ReleaseMode::Publish)
}

/// Start the track `track` in the new repository `repo` from the catalog
/// `base` of `source`. Every object `base` reaches and the publisher's trust
/// root history are copied, and a successor of `base` that names the track
/// becomes the new repository's first catalog: the track starts with the
/// very packages `source` published, under the same package IDs, without a
/// rebuild. Write the new repository's `publish-policy.kdl` first when
/// `base` requires one for later publications.
pub(crate) fn branch_catalog(
    source: &Path,
    repo: &Path,
    keys: &(impl KeySpecs + ?Sized),
    base: &str,
    track: &Track,
) -> Result<String> {
    validate_digest(base)?;
    ensure!(
        !track.is_rolling(),
        "a branch starts a named track; rolling is the default"
    );
    let source_trust =
        trust::Store::read(source)?.context("the source repository has no trust root")?;
    let publisher = source_trust.verified.current().publisher.clone();
    let _lock = lock_repo(repo)?;
    ensure!(
        publication_base(repo)?.is_none() && !path_present(&repo.join("catalogs"))?,
        "repository {} already has catalogs; branch into a new repository",
        repo.display()
    );
    ensure!(
        trust::Store::read(repo)?.is_none(),
        "repository {} already has a trust root; the branch copies the source's",
        repo.display()
    );
    let trust_dir = repo.join(trust::TRUST_DIR);
    std::fs::create_dir(&trust_dir)?;
    for entry in std::fs::read_dir(source.join(trust::TRUST_DIR))? {
        let entry = entry?;
        if !entry.file_name().as_encoded_bytes().starts_with(b".") {
            std::fs::copy(entry.path(), trust_dir.join(entry.file_name()))?;
        }
    }
    File::open(&trust_dir)?.sync_all()?;
    let key = Publication::open(repo, keys)?;
    let catalog =
        read_catalog_with_freshness(source, base, &publisher, key.anchor(), Freshness::Pinned)?;
    ensure!(
        catalog.track != *track,
        "catalog {base} already belongs to track {track}"
    );
    super::release::copy_catalog_objects(source, repo, catalog, base)?;
    let mut catalog = publication_root(repo, &publisher, &key, Some(base))?;
    catalog.track = track.clone();
    write_catalog(repo, catalog, &key)
}

/// Mark the repository's track as ended, naming the track that replaces
/// it. Clients report the end of life and its successor; the repository
/// can still publish fixes, and every later catalog keeps the mark.
pub(crate) fn end_track(
    repo: &Path,
    publisher: &str,
    keys: &(impl KeySpecs + ?Sized),
    base: &str,
    successor: &Track,
) -> Result<String> {
    validate_publisher(publisher)?;
    validate_digest(base)?;
    let key = Publication::open(repo, keys)?;
    let _lock = lock_repo(repo)?;
    let current = publication_base(repo)?.context("repository has no catalog to end")?;
    ensure!(
        current == base,
        "end-of-life base is stale: expected {base}, current is {current}"
    );
    let mut catalog = publication_root(repo, publisher, &key, Some(&current))?;
    ensure!(
        catalog.track != *successor,
        "track {successor} cannot succeed itself"
    );
    if let Some(previous) = &catalog.end_of_life {
        ensure!(
            previous == successor,
            "track {} already ended with successor {previous}",
            catalog.track
        );
        return Ok(current);
    }
    catalog.end_of_life = Some(successor.clone());
    write_catalog(repo, catalog, &key)
}

/// Lock the repository and read its trust root history.
#[cfg(test)]
pub(crate) fn publish_bundle(
    repo: &Path,
    bundle: &Path,
    key: &(impl KeySpecs + ?Sized),
    builder_key: &Path,
    reviewed_recipe: &str,
) -> Result<Vec<String>> {
    publish_packages(PublishRequest {
        repo,
        keys: key,
        input: PackageInput::Bundle {
            bundle,
            builder_key,
            reviewed_recipe,
            witnesses: &[],
            source_cache: None,
        },
    })
}

#[derive(Clone)]
pub(crate) struct BuildWitness {
    pub key: PathBuf,
    pub attestation: PathBuf,
}

fn verify_publication(
    bundle: &Path,
    builder_key: &Path,
    reviewed_recipe: &str,
    witnesses: &[BuildWitness],
    publisher_keys: &BTreeSet<PublicKey>,
) -> Result<(Root, Vec<Manifest>, VerifiedBuild)> {
    ensure!(
        witnesses.len() < MAX_BUILDERS,
        "at most {MAX_BUILDERS} build signers are supported"
    );
    let distinct = |builder: &PublicKey| {
        ensure!(
            !publisher_keys.contains(builder),
            "builder and publisher must use distinct keys"
        );
        Ok(())
    };
    let bundle = Root::open(bundle)?;
    let builder = read_key(builder_key)?;
    distinct(&builder)?;
    let (manifests, mut verified) = verify_bundle(&bundle, &builder, reviewed_recipe)?;
    for witness in witnesses {
        let builder = read_key(&witness.key)?;
        distinct(&builder)?;
        let file = File::from(open(
            &witness.attestation,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        ensure!(
            file.metadata()?.is_file(),
            "witness attestation must be a regular file"
        );
        let envelope = read_limited(file, ATTESTATION_LIMIT)?;
        verified
            .add_witness(&envelope, &builder)
            .with_context(|| format!("verifying witness {}", witness.attestation.display()))?;
    }
    Ok((bundle.subdir("proto")?, manifests, verified))
}

#[cfg(test)]
pub(crate) fn publish_release_default(
    repo: &Path,
    key: &(impl KeySpecs + ?Sized),
    document: &Path,
) -> Result<String> {
    publish_release(PublishRequest {
        repo,
        keys: key,
        input: ReleaseInput {
            document,
            source_cache: None,
            mode: ReleaseMode::Publish,
        },
    })
}

#[derive(Clone, Copy)]
pub(crate) enum ReleaseMode<'a> {
    Publish,
    Prepare,
    RequireCandidate(&'a str),
}

impl ReleaseMode<'_> {
    fn check(self, hash: &str) -> Result<()> {
        if let Self::RequireCandidate(expected) = self {
            validate_digest(expected)?;
            ensure!(
                expected == hash,
                "release candidate differs from tested catalog {expected}: got {hash}"
            );
        }
        Ok(())
    }
}

pub(crate) struct ReleaseInput<'a> {
    pub document: &'a Path,
    pub source_cache: Option<&'a Path>,
    pub mode: ReleaseMode<'a>,
}

pub(crate) fn publish_release(
    request: PublishRequest<'_, ReleaseInput<'_>, impl KeySpecs + ?Sized>,
) -> Result<String> {
    let PublishRequest {
        repo,
        keys,
        input:
            ReleaseInput {
                document,
                source_cache,
                mode,
            },
    } = request;
    let bytes = read_limited(File::open(document)?, PUBLISH_RELEASE_LIMIT)?;
    let release = publish_release::parse(std::str::from_utf8(&bytes)?)
        .with_context(|| format!("reading release {}", document.display()))?;
    let parent = document.parent().unwrap_or_else(|| Path::new("."));
    let key = Publication::open(repo, keys)?;
    let _lock = lock_repo(repo)?;
    let current = publication_base(repo)?;
    ensure!(
        release.base == current,
        "release base is stale: expected {}, current is {}",
        release.base.as_deref().unwrap_or("empty"),
        current.as_deref().unwrap_or("empty"),
    );
    let mut catalog = publication_catalog(repo, &release.publisher, &key, current.as_deref())?;
    let publishes_bundles = release
        .changes
        .iter()
        .any(|change| matches!(change, publish_release::Change::Bundle { .. }));
    ensure!(
        source_cache.is_none() || publishes_bundles,
        "--source-cache requires a release with build bundles"
    );
    let policy = read_publish_policy(repo, &catalog, publishes_bundles)?;
    let source_cache = source_cache.map(Root::open).transpose()?;
    ensure!(
        !release.refresh_profiles
            || policy
                .as_ref()
                .is_some_and(|policy| !policy.profiles.is_empty()),
        "refresh-profiles requires release composition profiles in the publish policy"
    );
    if publishes_bundles {
        prepare_objects(repo)?;
    }
    let mut changed = false;
    for change in release.changes {
        match change {
            publish_release::Change::Bundle {
                id,
                path,
                builder_key,
                recipe,
                mut witnesses,
            } => {
                for witness in &mut witnesses {
                    witness.key = parent.join(&witness.key);
                    witness.attestation = parent.join(&witness.attestation);
                }
                let (proto, manifests, verified) = verify_publication(
                    &parent.join(path),
                    &parent.join(builder_key),
                    &recipe,
                    &witnesses,
                    &key.keys(),
                )
                .with_context(|| format!("verifying bundle for {id}"))?;
                ensure!(
                    manifests.iter().any(|manifest| manifest.id() == id),
                    "bundle for {id} contains only {}",
                    manifests
                        .iter()
                        .map(Manifest::id)
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                // A build's outputs share one attestation and are published together.
                for manifest in manifests {
                    let output = manifest.id();
                    changed |= stage_manifest(
                        repo,
                        &mut catalog,
                        &proto,
                        manifest,
                        Some(&verified),
                        policy.as_ref(),
                        source_cache.as_ref(),
                    )
                    .with_context(|| format!("staging {output}"))?;
                }
            }
            publish_release::Change::Withdraw(id) => changed |= catalog.withdraw(&id)?,
            publish_release::Change::Obsolete(id) => changed |= catalog.obsolete(&id)?,
            publish_release::Change::Rename { id, to } => changed |= catalog.rename(&id, to)?,
        }
    }
    if changed || release.refresh_profiles {
        catalog.rename_targets()?;
        let previous = (!changed).then(|| catalog.release_profiles.clone());
        check_profiles(
            repo,
            &mut catalog,
            current.as_deref(),
            policy.as_ref(),
            key.anchor(),
        )?;
        if previous.is_none_or(|profiles| profiles != catalog.release_profiles) {
            return write_catalog_document(repo, catalog, &key, mode);
        }
    }
    let hash = current.context("empty release has no published catalog")?;
    mode.check(&hash)?;
    Ok(hash)
}

pub(super) fn publication_base(repo: &Path) -> Result<Option<String>> {
    ensure!(
        !path_present(&repo.join(".tuf"))?,
        "cannot publish to a TUF-managed repository cache"
    );
    path_present(&repo.join("current"))?
        .then(|| read_current(repo))
        .transpose()
}

/// The catalog signers and repository trust root history of one publication.
pub(super) struct Publication {
    signers: Signers,
    trust: trust::Store,
    /// The repository's whole trust history: the publisher's own pin for
    /// its catalogs.
    anchor: Vec<u8>,
    /// What this publication writes to the repository.
    batch: Batch,
}

impl Publication {
    /// Load the signing keys. They must be exactly the catalog threshold of
    /// catalog keys in the repository's newest trust root version.
    pub(super) fn open(repo: &Path, keys: &(impl KeySpecs + ?Sized)) -> Result<Self> {
        let signers = Signers::open(keys)?;
        let trust = Self::read_trust(repo, &signers)?;
        Ok(Self {
            anchor: trust.pin()?,
            signers,
            trust,
            batch: Batch::new(repo)?,
        })
    }

    fn read_trust(repo: &Path, signers: &Signers) -> Result<trust::Store> {
        let trust = trust::Store::read(repo)?.with_context(|| {
            format!(
                "repository {} has no publisher trust root; create one with `cps repo trust init`",
                repo.display()
            )
        })?;
        let current = trust.verified.current();
        let keys = signers.public_keys();
        ensure!(
            keys.is_subset(&current.catalog_keys()),
            "a signing key is not a catalog key of trust root version {}",
            current.version
        );
        ensure!(
            keys.len() == current.catalog_threshold,
            "trust root version {} requires exactly {} catalog signing keys, got {}",
            current.version,
            current.catalog_threshold,
            keys.len()
        );
        Ok(trust)
    }

    /// Re-read the trust root history while the caller holds the repository
    /// lock. Trust root changes take the same lock, so a key revoked after
    /// `open` cannot sign under the history it was loaded with.
    fn locked_trust(&self, repo: &Path) -> Result<trust::Store> {
        let trust = Self::read_trust(repo, &self.signers)?;
        ensure!(
            trust.verified.genesis() == self.trust.verified.genesis(),
            "repository trust root changed while publishing"
        );
        Ok(trust)
    }

    fn anchor(&self) -> &[u8] {
        &self.anchor
    }

    /// Every key of every trust root version.
    fn keys(&self) -> BTreeSet<PublicKey> {
        self.trust.verified.keys()
    }
}

pub(super) fn publication_catalog(
    repo: &Path,
    publisher: &str,
    key: &Publication,
    current: Option<&str>,
) -> Result<Catalog> {
    match current {
        Some(hash) => {
            read_catalog_with_freshness(repo, hash, publisher, key.anchor(), Freshness::Pinned)
        }
        None => Ok(Catalog::empty(publisher)),
    }
}

/// The signed root of the publication base, with no shards loaded yet.
fn publication_root(
    repo: &Path,
    publisher: &str,
    key: &Publication,
    current: Option<&str>,
) -> Result<Catalog> {
    match current {
        Some(hash) => read_root(repo, hash, publisher, key.anchor(), Freshness::Pinned),
        None => Ok(Catalog::empty(publisher)),
    }
}

fn publish_manifests(
    repo: &Path,
    proto: &Root,
    manifests: Vec<(Manifest, Option<&VerifiedBuild>)>,
    key: &Publication,
    source_cache: Option<&Root>,
) -> Result<Vec<String>> {
    let _lock = lock_repo(repo)?;
    let current = publication_base(repo)?;
    let publisher = &manifests
        .first()
        .context("no manifests to publish")?
        .0
        .publisher;
    let mut catalog = publication_root(repo, publisher, key, current.as_deref())?;
    // Plain publications touch only the shards of the published names. Build
    // evidence and publish policies may depend on every record.
    if path_present(&repo.join(PUBLISH_POLICY))?
        || manifests.iter().any(|(_, evidence)| evidence.is_some())
    {
        catalog.load_all(repo)?;
    } else {
        catalog.load_names(
            repo,
            manifests.iter().map(|(manifest, _)| manifest.name.as_str()),
        )?;
    }
    let policy = read_publish_policy(repo, &catalog, true)?;
    prepare_objects(repo)?;
    let repo_dir = crate::io_util::RepoDir::open(repo)?;
    let proto_dir = crate::io_util::RepoDir::from_file(proto.as_file().try_clone()?);
    // When publishing multiple plain manifests in one batch, ingest all blobs
    // across every manifest in a single parallel sweep instead of per-manifest.
    type PreStagedManifest = (BTreeMap<String, FileDigest>, BTreeSet<String>);
    let mut pre_staged: Vec<Option<PreStagedManifest>> =
        if manifests.len() > 1 && manifests.iter().all(|(_, ev)| ev.is_none()) {
            let mut work: Vec<(usize, String, bool)> = Vec::new();
            for (index, (manifest, _)) in manifests.iter().enumerate() {
                let tmpfiles: BTreeSet<String> = manifest
                    .systemd
                    .iter()
                    .filter(|effect| matches!(effect, SystemdAction::Tmpfiles(_)))
                    .map(SystemdAction::path)
                    .collect();
                for path in manifest.payload_paths() {
                    work.push((index, path.to_owned(), tmpfiles.contains(path)));
                }
            }
            let stored = parallel::map_on(6, &work, |(index, path, is_tmpfiles)| {
                let input = proto_dir
                    .file(path)
                    .with_context(|| format!("reading build output {path}"))?;
                let (file, is_elf) = store_blob(repo, &repo_dir, &input, *is_tmpfiles, None)
                    .with_context(|| format!("publishing {path}"))?;
                Ok((*index, path.clone(), file, is_elf))
            })?;
            let mut per_manifest: Vec<Option<PreStagedManifest>> = (0..manifests.len())
                .map(|_| Some((BTreeMap::new(), BTreeSet::new())))
                .collect();
            for (index, path, file, is_elf) in stored {
                let (artifacts, elf_paths) = per_manifest[index].as_mut().unwrap();
                if is_elf {
                    elf_paths.insert(path.clone());
                }
                artifacts.insert(path, file);
            }
            per_manifest
        } else {
            (0..manifests.len()).map(|_| None).collect()
        };

    let mut ids = Vec::with_capacity(manifests.len());
    let mut changed = false;
    for ((manifest, evidence), staged) in manifests.into_iter().zip(pre_staged.iter_mut()) {
        let id = manifest.id();
        ensure!(
            !catalog.renames.contains_key(&manifest.name),
            "cannot publish {id} under a renamed package name"
        );
        changed |= stage_manifest_with(
            repo,
            &repo_dir,
            &mut catalog,
            proto,
            manifest,
            evidence,
            policy.as_ref(),
            source_cache,
            staged.take(),
        )?;
        ids.push(id);
    }
    if changed {
        check_profiles(
            repo,
            &mut catalog,
            current.as_deref(),
            policy.as_ref(),
            key.anchor(),
        )?;
        write_catalog(repo, catalog, key)?;
    }
    Ok(ids)
}

fn stage_manifest(
    repo: &Path,
    catalog: &mut Catalog,
    proto: &Root,
    manifest: Manifest,
    evidence: Option<&VerifiedBuild>,
    policy: Option<&PublicationPolicy>,
    source_cache: Option<&Root>,
) -> Result<bool> {
    let repo_dir = crate::io_util::RepoDir::open(repo)?;
    stage_manifest_with(
        repo,
        &repo_dir,
        catalog,
        proto,
        manifest,
        evidence,
        policy,
        source_cache,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn stage_manifest_with(
    repo: &Path,
    repo_dir: &crate::io_util::RepoDir,
    catalog: &mut Catalog,
    proto: &Root,
    manifest: Manifest,
    evidence: Option<&VerifiedBuild>,
    policy: Option<&PublicationPolicy>,
    source_cache: Option<&Root>,
    pre_staged: Option<(BTreeMap<String, FileDigest>, BTreeSet<String>)>,
) -> Result<bool> {
    ensure!(
        source_cache.is_none() || policy.is_some_and(|policy| policy.archive_build_inputs),
        "--source-cache requires archive-build-inputs in the publish policy"
    );
    ensure!(
        manifest.publisher == catalog.publisher,
        "bundle belongs to a different publisher"
    );
    let id = manifest.id();
    ensure!(
        !catalog.is_withdrawn(&id),
        "{id} was withdrawn and cannot be republished"
    );
    if let Some(cutoff) = catalog.obsoletions.get(&manifest.name) {
        ensure!(
            manifest.version.semantic() > cutoff.semantic(),
            "{id} is obsolete through {cutoff}"
        );
    }
    if let Some(policy) = policy {
        policy.verify(&id, evidence)?;
        catalog.attestations_required = true;
        catalog.toolchains_verified |= policy.verify_toolchains;
    }
    if let Some(evidence) = evidence {
        for key in &catalog.trust_keys {
            let publisher = key.key_id();
            ensure!(
                evidence.builders().all(|builder| builder != publisher),
                "a publisher trust root key cannot sign builds"
            );
        }
    }
    let (artifacts, elf_paths) = match pre_staged {
        Some(pair) => pair,
        None => {
            let tmpfiles: std::collections::BTreeSet<_> = manifest
                .systemd
                .iter()
                .filter(|effect| matches!(effect, SystemdAction::Tmpfiles(_)))
                .map(SystemdAction::path)
                .collect();
            let paths: Vec<_> = manifest.payload_paths().into_iter().collect();
            let proto_dir = crate::io_util::RepoDir::from_file(proto.as_file().try_clone()?);
            let stored = parallel::map_on(6, &paths, |&path| {
                let expected = evidence
                    .map(|build| {
                        build
                            .artifacts
                            .get(path)
                            .context("missing verified build output")
                    })
                    .transpose()?;
                let input = proto_dir
                    .file(path)
                    .with_context(|| format!("reading build output {path}"))?;
                let (file, is_elf) =
                    store_blob(repo, repo_dir, &input, tmpfiles.contains(path), expected)
                        .with_context(|| format!("publishing {path}"))?;
                Ok((path.to_owned(), file, is_elf))
            })?;
            let mut artifacts = BTreeMap::new();
            let mut elf_paths = BTreeSet::new();
            for (path, file, is_elf) in stored {
                if is_elf {
                    elf_paths.insert(path.clone());
                }
                artifacts.insert(path, file);
            }
            (artifacts, elf_paths)
        }
    };
    // Generated ELF declarations come from the stored blobs, the bytes that
    // the catalog publishes.
    let manifest = crate::generate::elf::published_manifest_with_filter(
        manifest,
        &artifacts,
        |path| elf_paths.contains(path),
        |_, file| repo_dir.file(&format!("blobs/{}", file.sha256)),
    )?;
    let unchanged_manifest = if let Some(existing) = catalog.entries.get(&id) {
        let previous = read_package(repo, &catalog.publisher, &id, existing)?;
        ensure!(
            previous.manifest == manifest,
            "{id} was already published with different content"
        );
        true
    } else {
        let document = manifest_text(&manifest);
        ensure!(
            document.len() as u64 <= MANIFEST_LIMIT,
            "manifest exceeds {MANIFEST_LIMIT} bytes"
        );
        let sha256 = store(repo, "manifests", document.as_bytes())?;
        catalog
            .entries
            .insert(id.clone(), CatalogEntry::new(sha256, &manifest));
        false
    };
    if let Some(evidence) = evidence {
        ensure!(
            evidence
                .published
                .get(&id)
                .is_some_and(|published| catalog.entries[&id].manifest_digest() == published.sha256),
            "build attestation names a different published manifest for {id}"
        );
        let envelope = evidence.envelope()?;
        let hash = digest(&envelope);
        let added_attestation = if let Some(previous) = catalog.attestations.get(&id) {
            ensure!(
                previous == &hash,
                "{id} already has a different build attestation"
            );
            read_object(repo, "attestations", previous, ATTESTATION_LIMIT)?;
            false
        } else {
            let hash = store(repo, "attestations", &envelope)?;
            catalog.attestations.insert(id.clone(), hash);
            true
        };
        let added_reproducibility = if evidence.is_reproducible() {
            match catalog.reproducibility.get(&id) {
                Some(previous)
                    if previous.status == rebuild::ReproducibilityStatus::Reproducible =>
                {
                    false
                }
                _ => {
                    catalog.reproducibility.insert(
                        id.clone(),
                        rebuild::ReproducibilityRecord::reproducible(None),
                    );
                    true
                }
            }
        } else {
            false
        };
        let added_inputs = if policy.is_some_and(|policy| policy.archive_build_inputs) {
            rebuild::archive(repo, catalog, &id, evidence)?
        } else {
            false
        };
        let require_archives = policy.is_some_and(|policy| policy.require_source_archives);
        let added_sources = if source_cache.is_some() || require_archives {
            source_archive::stage(repo, catalog, &id, &evidence.recipe, source_cache)?.0
        } else {
            false
        };
        let enabled_requirement = require_archives && !catalog.source_archives_required;
        catalog.source_archives_required |= require_archives;
        return Ok(!unchanged_manifest
            || added_attestation
            || added_reproducibility
            || added_inputs
            || added_sources
            || enabled_requirement);
    } else if unchanged_manifest {
        return Ok(false);
    }
    Ok(true)
}

/// Enable signed per-shard file lookup indexes for this publisher's catalogs.
pub(crate) fn enable_file_index(
    repo: &Path,
    publisher: &str,
    key: &(impl KeySpecs + ?Sized),
) -> Result<String> {
    validate_publisher(publisher)?;
    let key = Publication::open(repo, key)?;
    let _lock = lock_repo(repo)?;
    let hash = publication_base(repo)?.context("repository has no catalog to index")?;
    let mut catalog = publication_catalog(repo, publisher, &key, Some(&hash))?;
    if catalog.file_index {
        for index in catalog.file_indexes() {
            read_file_index(repo, &index)?;
        }
        return Ok(hash);
    }
    prepare_objects(repo)?;
    catalog.file_index = true;
    write_catalog_document(repo, catalog, &key, ReleaseMode::Publish)
}

/// Widen an admitted composition's rollout while retaining every other release field.
pub(crate) fn widen_rollout(
    repo: &Path,
    publisher: &str,
    key: &(impl KeySpecs + ?Sized),
    base: &str,
    profile: &str,
    percentage: u8,
) -> Result<String> {
    validate_publisher(publisher)?;
    validate_name(profile)?;
    validate_digest(base)?;
    ensure!(
        percentage <= 100,
        "rollout percentage must be between 0 and 100"
    );
    let key = Publication::open(repo, key)?;
    let _lock = lock_repo(repo)?;
    let current = publication_base(repo)?.context("repository has no release to widen")?;
    ensure!(
        current == base,
        "rollout base is stale: expected {base}, current is {current}"
    );
    // A rollout changes only the root: every shard and file index is reused.
    let mut catalog = publication_root(repo, publisher, &key, Some(&current))?;
    let profile = catalog
        .release_profiles
        .get_mut(profile)
        .context("unknown release profile")?;
    let previous = profile
        .rollout_percentage
        .context("profile has no phased rollout")?;
    ensure!(
        percentage > previous,
        "rollout must increase from {previous}%"
    );
    profile.rollout_percentage = Some(percentage);
    write_catalog_document(repo, catalog, &key, ReleaseMode::Publish)
}

/// Replace withdrawal records admitted through catalog sequence `through` with
/// signed tombstones, under the explicit retention cutoff recorded in the root.
///
/// Historical catalogs keep their full records, so pinned plans and profiles
/// that name them still resolve while their objects are kept. A tombstone keeps
/// the manifest digest: the ID cannot be republished, and installed copies
/// still verify against later catalogs.
pub(crate) fn prune_withdrawals(
    repo: &Path,
    publisher: &str,
    key: &(impl KeySpecs + ?Sized),
    base: &str,
    through: u64,
) -> Result<(String, usize)> {
    validate_publisher(publisher)?;
    validate_digest(base)?;
    let key = Publication::open(repo, key)?;
    let _lock = lock_repo(repo)?;
    let current = publication_base(repo)?.context("repository has no catalog to prune")?;
    ensure!(
        current == base,
        "pruning base is stale: expected {base}, current is {current}"
    );
    let mut catalog = publication_catalog(repo, publisher, &key, Some(&current))?;
    let pruned = catalog.prune_withdrawals(through)?;
    if pruned == 0 && catalog.pruned_through == through {
        let previous = publication_root(repo, publisher, &key, Some(&current))?;
        if previous.pruned_through == through {
            return Ok((current, 0));
        }
    }
    Ok((write_catalog(repo, catalog, &key)?, pruned))
}

/// Update one shard's file index from its previous index: only manifests
/// added to the shard are read.
pub(super) fn write_catalog(repo: &Path, catalog: Catalog, key: &Publication) -> Result<String> {
    write_catalog_document(repo, catalog, key, ReleaseMode::Publish)
}

fn write_catalog_document(
    repo: &Path,
    mut catalog: Catalog,
    key: &Publication,
    mode: ReleaseMode<'_>,
) -> Result<String> {
    catalog.rename_targets()?;
    catalog.check_source_archives()?;
    catalog.sequence = catalog.next_sequence()?.get();
    let trust = key.locked_trust(repo)?;
    let current = trust.verified.current();
    ensure!(
        current.publisher == catalog.publisher,
        "repository trust root belongs to publisher {}, not {}",
        current.publisher,
        catalog.publisher
    );
    current.check_unexpired()?;
    if let Some(warning) = current.expiry_warning() {
        eprintln!("Warning: {warning}");
    }
    // The new catalog carries the newest versions of the repository's trust
    // history, which must continue the history of the catalog it replaces.
    let chain = trust.catalog_chain();
    catalog.trust.check_successor(&chain)?;
    let verified = chain.verify(&catalog.publisher)?;
    catalog.trust_keys = verified.keys();
    catalog.trust_genesis = verified.genesis().to_owned();
    catalog.trust = chain;
    catalog.validate_profile_build_trust()?;
    prepare_objects(repo)?;
    let root = catalog.commit(repo)?;
    key.batch.sync()?;
    let payload = serde_json::to_vec(&root)?;
    if let ReleaseMode::RequireCandidate(expected) = mode {
        validate_digest(expected)?;
        let candidate = read_object(repo, "catalogs", expected, CATALOG_ROOT_LIMIT)
            .with_context(|| format!("release candidate differs from tested catalog {expected}"))?;
        let opened = shards::open(&candidate)?;
        ensure!(
            opened.payload == payload,
            "release candidate differs from tested catalog {expected}"
        );
        opened.verify(&verified, expected)?;
        File::open(repo)?.sync_all()?;
        write_atomic(
            &repo.join("current"),
            format!("{expected}\n").as_bytes(),
            false,
        )?;
        return Ok(expected.to_owned());
    }
    let signed = shards::seal(&payload, &key.signers)?;
    ensure!(
        signed.len() as u64 <= CATALOG_ROOT_LIMIT,
        "catalog root exceeds {CATALOG_ROOT_LIMIT} bytes"
    );
    let hash = digest(&signed);
    write_atomic(&repo.join("catalogs").join(&hash), &signed, true)?;
    File::open(repo)?.sync_all()?;
    if !matches!(mode, ReleaseMode::Prepare) {
        write_atomic(&repo.join("current"), format!("{hash}\n").as_bytes(), false)?;
    }
    Ok(hash)
}

struct PublicationPolicy {
    approved: BTreeSet<String>,
    recipes: BTreeMap<String, publish_policy::RecipeApproval>,
    minimum_builders: usize,
    verify_toolchains: bool,
    archive_build_inputs: bool,
    require_source_archives: bool,
    require_reproducible: bool,
    profiles: BTreeMap<String, publish_policy::Profile>,
}

impl PublicationPolicy {
    fn verify(&self, id: &str, evidence: Option<&VerifiedBuild>) -> Result<()> {
        let build = evidence.context("publish policy requires an attested build bundle")?;
        let approval = self
            .recipes
            .get(id)
            .filter(|approval| approval.sha256 == build.recipe_sha256)
            .with_context(|| format!("build recipe is not approved for {id}"))?;
        ensure!(
            build
                .builders()
                .all(|builder| self.approved.contains(builder)),
            "build signer is not authorized by publish policy"
        );
        ensure!(
            build.builders().len() >= self.minimum_builders,
            "publish policy requires {} distinct build signers",
            self.minimum_builders
        );
        ensure!(
            !self.require_reproducible || build.is_reproducible(),
            "publish policy requires a reproducible build for {id}"
        );
        if let Some(config) = &approval.toolchain_config {
            crate::build::verify_toolchain(config, &build.recipe, &build.toolchain)
                .with_context(|| format!("checking the build toolchain for {id}"))?;
        }
        Ok(())
    }
}

fn check_profiles(
    repo: &Path,
    catalog: &mut Catalog,
    current: Option<&str>,
    policy: Option<&PublicationPolicy>,
    key: &[u8],
) -> Result<()> {
    if let Some(policy) = policy.filter(|policy| !policy.profiles.is_empty()) {
        let release_profiles = profiles::check(repo, catalog, current, &policy.profiles, key)?;
        catalog.check_profile_guards(&release_profiles)?;
        catalog.profiles_required = true;
        catalog.release_profiles = release_profiles;
    }
    Ok(())
}

fn read_publish_policy(
    repo: &Path,
    catalog: &Catalog,
    publishes_bundles: bool,
) -> Result<Option<PublicationPolicy>> {
    if !path_present(&repo.join(PUBLISH_POLICY))? {
        ensure!(
            !catalog.profiles_required && (!publishes_bundles || !catalog.attestations_required),
            "protected repository is missing {PUBLISH_POLICY}"
        );
        return Ok(None);
    }
    ensure!(
        !publishes_bundles || catalog.attestations_required || catalog.entries.is_empty(),
        "configure publish policy before the repository's first publication"
    );
    let bytes = read_limited(
        Root::open(repo)?.file(PUBLISH_POLICY)?,
        PUBLISH_POLICY_LIMIT,
    )?;
    let policy = publish_policy::parse(std::str::from_utf8(&bytes)?, repo)
        .with_context(|| format!("reading {PUBLISH_POLICY}"))?;
    ensure!(
        policy.publisher == catalog.publisher,
        "publish policy names a different publisher"
    );
    ensure!(
        !catalog.profiles_required || !policy.profiles.is_empty(),
        "protected repository requires release composition profiles"
    );
    if publishes_bundles {
        ensure!(
            !catalog.source_archives_required || policy.require_source_archives,
            "protected repository requires source archives"
        );
        ensure!(
            catalog.build_inputs.is_empty() || policy.archive_build_inputs,
            "protected repository requires archiving rebuild inputs"
        );
        ensure!(
            !catalog.toolchains_verified || policy.verify_toolchains,
            "protected repository requires toolchain verification"
        );
        ensure!(
            !policy.verify_toolchains
                || catalog.toolchains_verified
                || (catalog.entries.is_empty() && catalog.withdrawals.is_empty()),
            "enable toolchain verification before the repository's first publication"
        );
    }
    let mut approved = BTreeSet::new();
    if publishes_bundles {
        for path in policy.builder_keys {
            let key = read_key(&repo.join(path))?;
            approved.insert(key.key_id());
        }
        ensure!(
            approved.len() >= policy.minimum_builders,
            "publish policy has fewer distinct builder keys than its threshold"
        );
    }
    Ok(Some(PublicationPolicy {
        approved,
        recipes: policy.recipes,
        minimum_builders: policy.minimum_builders,
        verify_toolchains: policy.verify_toolchains,
        archive_build_inputs: policy.archive_build_inputs,
        require_source_archives: policy.require_source_archives,
        require_reproducible: policy.require_reproducible,
        profiles: policy.profiles,
    }))
}

/// Blobs this process has already checked under a repository, so a batch
/// that reuses a payload many times reads the stored copy once.
static VERIFIED_BLOBS: std::sync::LazyLock<std::sync::Mutex<BTreeSet<PathBuf>>> =
    std::sync::LazyLock::new(Default::default);

const SMALL_BLOB_IN_MEMORY: u64 = 256 * 1024;

fn store_blob(
    repo: &Path,
    repo_dir: &crate::io_util::RepoDir,
    mut input: &File,
    validate_tmpfiles: bool,
    expected: Option<&FileDigest>,
) -> Result<(FileDigest, bool)> {
    use std::io::Write as _;

    let input_len = input.metadata()?.len();
    let limit = expected.map_or(u64::MAX, |file| file.size.saturating_add(1));
    if let Some(file) = expected {
        ensure!(input_len == file.size, "attested payload length mismatch");
    }
    let parent = repo.join("blobs");

    // Fast path for small blobs (<= 256 KiB): read + hash in memory first so we
    // never force Btrfs dirty-page writebacks via `ioctl_ficlone` and avoid
    // creating tempfiles for already-stored blobs.
    if input_len <= SMALL_BLOB_IN_MEMORY {
        let mut bytes = Vec::with_capacity(input_len as usize);
        (&mut input)
            .take(SMALL_BLOB_IN_MEMORY.saturating_add(1).min(limit))
            .read_to_end(&mut bytes)?;
        let size = bytes.len() as u64;
        if size <= SMALL_BLOB_IN_MEMORY {
            let is_elf = bytes.len() >= 4 && &bytes[..4] == object::elf::ELFMAG.as_slice();
            let hash = digest(&bytes);
            ensure!(
                expected.is_none_or(|file| file.size == size && file.sha256 == hash),
                "attested payload digest mismatch"
            );
            if validate_tmpfiles {
                ensure!(
                    size <= TMPFILES_LIMIT,
                    "tmpfiles payload exceeds {TMPFILES_LIMIT} bytes"
                );
                systemd::validate_tmpfiles(&bytes)?;
            }
            let path = parent.join(&hash);
            let already_verified = VERIFIED_BLOBS
                .lock()
                .is_ok_and(|verified| verified.contains(&path));
            if !already_verified {
                let intact = match repo_dir.optional_file(&format!("blobs/{hash}"))? {
                    Some(existing) => {
                        existing.metadata()?.len() == size
                            && digest_reader(existing.take(size.saturating_add(1)))? == hash
                    }
                    None => false,
                };
                if !intact {
                    match std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&path)
                    {
                        Ok(mut file) => file.write_all(&bytes)?,
                        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                            let mut temp = NamedTempFile::new_in(&parent)?;
                            temp.write_all(&bytes)?;
                            temp.persist(&path)?;
                        }
                        Err(err) => return Err(err.into()),
                    }
                }
                if let Ok(mut verified) = VERIFIED_BLOBS.lock() {
                    verified.insert(path);
                }
            }
            return Ok((FileDigest { sha256: hash, size }, is_elf));
        }
        // File grew past SMALL_BLOB_IN_MEMORY between stat and read; rewind and stream.
        use std::io::Seek as _;
        input.rewind()?;
    }

    let mut temp = NamedTempFile::new_in(&parent)?;
    // For large files (> 256 KiB) on the same CoW filesystem, reflink first so
    // we write zero data blocks and verify the private copy in a single pass.
    let mut is_elf = false;
    let mut tmpfiles_buf = validate_tmpfiles.then(Vec::new);
    let (size, hash) = if rustix::fs::ioctl_ficlone(temp.as_file(), input).is_ok() {
        let copied_len = temp.as_file().metadata()?.len();
        ensure!(copied_len <= limit, "attested payload length mismatch");
        let mut reader = temp.as_file_mut().take(limit);
        let mut hasher = sha2::Sha256::default();
        let mut total = 0u64;
        crate::io_util::with_io_buf(|buf| -> Result<()> {
            loop {
                match reader.read(buf) {
                    Ok(0) => return Ok(()),
                    Ok(count) => {
                        let chunk = &buf[..count];
                        if total == 0 && count >= 4 && &chunk[..4] == object::elf::ELFMAG.as_slice()
                        {
                            is_elf = true;
                        }
                        if let Some(out) = tmpfiles_buf.as_mut() {
                            ensure!(
                                (out.len() + count) as u64 <= TMPFILES_LIMIT,
                                "tmpfiles payload exceeds {TMPFILES_LIMIT} bytes"
                            );
                            out.extend_from_slice(chunk);
                        }
                        sha2::Digest::update(&mut hasher, chunk);
                        total += count as u64;
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) => return Err(error.into()),
                }
            }
        })?;
        (total, hex::encode(sha2::Digest::finalize(hasher)))
    } else {
        // Single pass: read once, hash the exact bytes written to `temp`.
        let mut reader = (&mut input).take(limit);
        let mut hasher = sha2::Sha256::default();
        let mut total = 0u64;
        crate::io_util::with_io_buf(|buf| -> Result<()> {
            loop {
                match reader.read(buf) {
                    Ok(0) => return Ok(()),
                    Ok(count) => {
                        let chunk = &buf[..count];
                        if total == 0 && count >= 4 && &chunk[..4] == object::elf::ELFMAG.as_slice()
                        {
                            is_elf = true;
                        }
                        if let Some(out) = tmpfiles_buf.as_mut() {
                            ensure!(
                                (out.len() + count) as u64 <= TMPFILES_LIMIT,
                                "tmpfiles payload exceeds {TMPFILES_LIMIT} bytes"
                            );
                            out.extend_from_slice(chunk);
                        }
                        sha2::Digest::update(&mut hasher, chunk);
                        temp.write_all(chunk)?;
                        total += count as u64;
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) => return Err(error.into()),
                }
            }
        })?;
        (total, hex::encode(sha2::Digest::finalize(hasher)))
    };
    ensure!(
        expected.is_none_or(|file| file.size == size && file.sha256 == hash),
        "attested payload digest mismatch"
    );
    if let Some(bytes) = tmpfiles_buf {
        systemd::validate_tmpfiles(&bytes)?;
    }
    let path = parent.join(&hash);
    let already_verified = VERIFIED_BLOBS
        .lock()
        .is_ok_and(|verified| verified.contains(&path));
    if !already_verified {
        let intact = match repo_dir.optional_file(&format!("blobs/{hash}"))? {
            Some(existing) => {
                existing.metadata()?.len() == size
                    && digest_reader(existing.take(size.saturating_add(1)))? == hash
            }
            None => false,
        };
        if !intact {
            temp.persist(&path)?;
        }
        if let Ok(mut verified) = VERIFIED_BLOBS.lock() {
            verified.insert(path);
        }
    }
    Ok((FileDigest { sha256: hash, size }, is_elf))
}
