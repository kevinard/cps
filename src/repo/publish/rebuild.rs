use super::{Publication, exact_publisher, publication_base, publication_catalog, write_catalog};

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use rustix::fs::{FileType, RenameFlags, renameat_with};
use serde::{Deserialize, Serialize};
use tempfile::TempDir;

use crate::{
    attestation::{
        ATTESTATION_LIMIT, RebuildEvidence, VerifiedBuild, attested_packages, verify_rebuild_inputs,
    },
    image::root::Root,
    kdl_format::build,
    model::{FileDigest, digest, digest_reader, validate_digest, validate_summary},
};

use crate::repo::{
    Catalog, KeySpecs, MANIFEST_LIMIT, lock_repo, read_catalog, read_current, read_key,
    read_limited, read_object, read_trust_root, store, write_atomic,
};

pub(in crate::repo) const OBJECTS: &str = "build-inputs";

/// Reproducibility verdict recorded in a signed catalog shard for an attested package.
/// Unverified packages omit a record rather than storing a placeholder.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum ReproducibilityStatus {
    Reproducible,
    NonReproducible,
}

/// Public reproducibility state reported by registry queries and CLI filters.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum ReproducibilityState {
    Unverified,
    Reproducible,
    NonReproducible,
}

impl ReproducibilityState {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Unverified => "unverified",
            Self::Reproducible => "reproducible",
            Self::NonReproducible => "non-reproducible",
        }
    }
}

/// Signed catalog record describing whether an attested build reproduced.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReproducibilityRecord {
    pub(crate) status: ReproducibilityStatus,
    /// Optional concise explanation when `status` is `NonReproducible`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reason: Option<String>,
    /// Optional witness builder key digest when a separate builder reproduced the build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) witness_key: Option<String>,
}

impl ReproducibilityRecord {
    pub(crate) fn reproducible(witness_key: Option<String>) -> Self {
        Self {
            status: ReproducibilityStatus::Reproducible,
            reason: None,
            witness_key,
        }
    }

    pub(crate) fn non_reproducible(reason: Option<String>) -> Result<Self> {
        let record = Self {
            status: ReproducibilityStatus::NonReproducible,
            reason,
            witness_key: None,
        };
        record.validate()?;
        Ok(record)
    }

    pub(crate) fn validate(&self) -> Result<()> {
        match self.status {
            ReproducibilityStatus::Reproducible => {
                ensure!(
                    self.reason.is_none(),
                    "reproducible build record cannot carry a non-reproducible reason"
                );
                if let Some(key) = &self.witness_key {
                    validate_digest(key).context("invalid reproducibility witness key digest")?;
                }
            }
            ReproducibilityStatus::NonReproducible => {
                ensure!(
                    self.witness_key.is_none(),
                    "non-reproducible build record cannot carry a witness key"
                );
                if let Some(reason) = &self.reason {
                    ensure!(
                        !reason.is_empty(),
                        "non-reproducible reason cannot be empty"
                    );
                    validate_summary(reason).context("invalid non-reproducible reason")?;
                }
            }
        }
        Ok(())
    }

    /// Reproducibility records are monotonic: once verified reproducible, a later
    /// catalog cannot downgrade the status or drop its witness key.
    pub(crate) fn preserved_by(&self, next: &Self) -> bool {
        match self.status {
            ReproducibilityStatus::Reproducible => {
                next.status == ReproducibilityStatus::Reproducible
                    && (self.witness_key.is_none() || self.witness_key == next.witness_key)
            }
            ReproducibilityStatus::NonReproducible => true,
        }
    }
}

/// One active attested package in the repository's reproducibility registry.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct ReproducibilityEntry {
    pub(crate) package: String,
    pub(crate) status: ReproducibilityState,
    pub(crate) attestation: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) witness_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reason: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::repo) struct Digests {
    pub(in crate::repo) recipe: String,
    /// The recipe's pinned templates, in recipe order.
    templates: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(in crate::repo) sources_archived: bool,
}

impl Digests {
    pub(in crate::repo) fn objects(&self) -> Vec<(&str, u64)> {
        std::iter::once((self.recipe.as_str(), build::RECIPE_LIMIT))
            .chain(
                self.templates
                    .iter()
                    .map(|template| (template.as_str(), MANIFEST_LIMIT)),
            )
            .collect()
    }

    pub(in crate::repo) fn preserved_by(&self, next: &Self) -> bool {
        self.recipe == next.recipe
            && self.templates == next.templates
            && (!self.sources_archived || next.sources_archived)
    }

    fn matches(&self, recipe: &[u8], evidence: &RebuildEvidence) -> bool {
        self.recipe == crate::model::digest(recipe)
            && self
                .templates
                .iter()
                .eq(evidence.recipe.manifests.iter().map(|pin| &pin.sha256))
    }
}

/// Record the rebuild inputs of one output. Every output of a build records
/// the same recipe and templates.
pub(in crate::repo) fn archive(
    repo: &Path,
    catalog: &mut Catalog,
    id: &str,
    evidence: &VerifiedBuild,
) -> Result<bool> {
    let inputs = Digests {
        recipe: store(repo, OBJECTS, &evidence.recipe_document)?,
        templates: evidence
            .templates
            .iter()
            .map(|input| store(repo, OBJECTS, &input.bytes))
            .collect::<Result<_>>()?,
        sources_archived: false,
    };
    if let Some(previous) = catalog.build_inputs.get(id) {
        ensure!(
            inputs.preserved_by(previous),
            "{id} already has different rebuild inputs"
        );
        return Ok(false);
    }
    catalog.build_inputs.insert(id.to_owned(), inputs);
    Ok(true)
}

pub(in crate::repo) struct ArchivedInputs {
    recipe_document: Vec<u8>,
    envelope: Vec<u8>,
    pub(in crate::repo) evidence: RebuildEvidence,
}

pub(in crate::repo) fn read_archived(
    repo: &Path,
    catalog: &Catalog,
    id: &str,
) -> Result<ArchivedInputs> {
    let inputs = catalog
        .build_inputs
        .get(id)
        .with_context(|| format!("no archived rebuild inputs for {id}"))?;
    let admitted = admitted_build(repo, catalog, id)?;
    let recipe_document = read_object(repo, OBJECTS, &inputs.recipe, build::RECIPE_LIMIT)?;
    let evidence = verify_rebuild_inputs(&admitted.envelope, id, &recipe_document, |pin| {
        ensure!(
            inputs.templates.contains(&pin.sha256),
            "archived rebuild inputs omit {}",
            pin.path
        );
        read_object(repo, OBJECTS, &pin.sha256, MANIFEST_LIMIT)
    })?;
    ensure!(
        inputs.matches(&recipe_document, &evidence),
        "archived rebuild inputs differ from the recipe for {id}"
    );
    admitted.check(&evidence, id)?;
    Ok(ArchivedInputs {
        recipe_document,
        envelope: admitted.envelope,
        evidence,
    })
}

pub(crate) fn build_recipe(
    repo: &Path,
    publisher: &str,
    key: &[u8],
    id: &str,
    pin: &str,
) -> Result<build::BuildRecipe> {
    let catalog = selected_catalog(repo, publisher, key, id, Some(pin))?;
    Ok(read_archived(repo, &catalog, id)?.evidence.recipe)
}

/// Extract an authenticated build recipe, its templates, and the admitted attestation.
/// Returns the path to the recipe in the new directory.
pub(crate) fn export_rebuild_inputs(
    repo: &Path,
    publisher: &str,
    trust_key: &Path,
    id: &str,
    pin: Option<&str>,
    output: &Path,
) -> Result<PathBuf> {
    let catalog = selected_catalog(repo, publisher, &read_trust_root(trust_key)?, id, pin)?;
    let inputs = read_archived(repo, &catalog, id)?;

    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let output_name = output
        .file_name()
        .context("missing rebuild output directory name")?;
    let directory = File::open(parent)?;
    let stage = TempDir::new_in(parent)?;
    let source = stage.path().join("source");
    fs::create_dir(&source)?;
    let templates = &inputs.evidence.templates;
    let recipe_name = if templates
        .iter()
        .any(|input| Path::new(&input.path).starts_with("build.kdl"))
    {
        "rebuild.kdl"
    } else {
        "build.kdl"
    };
    write_atomic(&source.join(recipe_name), &inputs.recipe_document, true)?;
    let mut directories = BTreeSet::from([source.clone()]);
    for input in templates {
        let path = source.join(&input.path);
        let parent = path
            .parent()
            .context("missing reviewed manifest directory")?;
        fs::create_dir_all(parent)?;
        directories.extend(
            parent
                .ancestors()
                .take_while(|path| path.starts_with(&source))
                .map(Path::to_owned),
        );
        write_atomic(&path, &input.bytes, true)?;
    }
    write_atomic(
        &stage.path().join("attestation.json"),
        &inputs.envelope,
        true,
    )?;
    for path in directories.iter().rev() {
        File::open(path)?.sync_all()?;
    }
    File::open(stage.path())?.sync_all()?;
    renameat_with(
        &directory,
        stage
            .path()
            .file_name()
            .context("missing rebuild staging directory")?,
        &directory,
        output_name,
        RenameFlags::NOREPLACE,
    )
    .context("publishing rebuild inputs directory")?;
    directory.sync_all()?;
    Ok(output.join("source").join(recipe_name))
}

/// Check a local rebuild against the build attestation admitted by the signed catalog.
/// The admitted statement covers every output of the build, so the rebuild must
/// reproduce every output's manifest and payloads, and each output's catalog entry
/// must name this same attestation. Returns the number of verified payloads.
pub(crate) fn verify_rebuild(
    repo: &Path,
    publisher: &str,
    trust_key: &Path,
    id: &str,
    pin: Option<&str>,
    bundle: &Path,
    witness_key: Option<&Path>,
) -> Result<usize> {
    let anchor = read_trust_root(trust_key)?;
    let catalog = selected_catalog(repo, publisher, &anchor, id, pin)?;
    Ok(verify_rebuild_in_catalog(repo, &catalog, id, bundle, witness_key)?.payloads)
}

struct VerifiedRebuild {
    packages: Vec<String>,
    payloads: usize,
    witness_key: Option<String>,
}

fn verify_rebuild_in_catalog(
    repo: &Path,
    catalog: &Catalog,
    id: &str,
    bundle: &Path,
    witness_key: Option<&Path>,
) -> Result<VerifiedRebuild> {
    let admitted = admitted_build(repo, catalog, id)?;
    let bundle = Root::open(bundle)?;
    let recipe = read_limited(bundle.file("build.kdl")?, build::RECIPE_LIMIT)?;
    let templates = bundle.subdir(crate::build::TEMPLATES)?;
    let build = verify_rebuild_inputs(&admitted.envelope, id, &recipe, |pin| {
        read_limited(templates.file(&pin.path)?, MANIFEST_LIMIT)
            .with_context(|| format!("reading rebuilt template {}", pin.path))
    })?;
    if let Some(inputs) = catalog.build_inputs.get(id) {
        ensure!(
            inputs.matches(&recipe, &build),
            "rebuild inputs differ from the signed archive for {id}"
        );
    }
    for package in build.packages() {
        let sibling = admitted_build(repo, catalog, package)
            .with_context(|| format!("checking {package} from the same build"))?;
        ensure!(
            sibling.attestation == admitted.attestation,
            "{package} names a different build attestation than {id}"
        );
        sibling.check(&build, package)?;
    }
    let verified_witness = if let Some(witness_key) = witness_key {
        let key = read_key(witness_key)?;
        ensure!(
            !catalog
                .publisher_keys()
                .iter()
                .any(|publisher| publisher.as_slice() == key),
            "publisher keys cannot serve as rebuild witnesses"
        );
        let envelope = read_limited(bundle.file("attestation.json")?, ATTESTATION_LIMIT)?;
        build.check_witness(&envelope, &key)?;
        Some(digest(&key))
    } else {
        None
    };
    // Check the rebuilt tree against the admitted payloads before any of its
    // bytes are parsed to derive the published manifests.
    verify_artifacts(&bundle.subdir("proto")?, &build.admitted_artifacts())?;
    let artifacts = build.check_outputs(&bundle)?;
    Ok(VerifiedRebuild {
        packages: build.packages().to_vec(),
        payloads: artifacts.len(),
        witness_key: verified_witness,
    })
}

/// Verify a local rebuilt bundle against the current catalog and record every
/// output of that build as reproducible in a signed catalog update.
pub(crate) fn record_reproducible_rebuild(
    repo: &Path,
    signing_key: &(impl KeySpecs + ?Sized),
    id: &str,
    bundle: &Path,
    witness_key: Option<&Path>,
) -> Result<(String, usize, Vec<String>)> {
    let publisher = exact_publisher(id)?;
    Root::open(repo)?;
    let key = Publication::open(repo, signing_key)?;
    let _lock = lock_repo(repo)?;
    let current = publication_base(repo)?.context("repository has no published catalog")?;
    let mut catalog = publication_catalog(repo, publisher, &key, Some(&current))?;
    let verified = verify_rebuild_in_catalog(repo, &catalog, id, bundle, witness_key)?;
    let mut changed = false;
    for package in &verified.packages {
        let next_witness = verified.witness_key.clone().or_else(|| {
            catalog
                .reproducibility
                .get(package)
                .and_then(|record| record.witness_key.clone())
        });
        let record = ReproducibilityRecord::reproducible(next_witness);
        if let Some(previous) = catalog.reproducibility.get(package) {
            ensure!(
                previous.preserved_by(&record),
                "{package} already has a different reproducibility witness"
            );
            if previous == &record {
                continue;
            }
        }
        catalog.reproducibility.insert(package.clone(), record);
        changed = true;
    }
    let hash = if changed {
        write_catalog(repo, catalog, &key)?
    } else {
        current
    };
    Ok((hash, verified.payloads, verified.packages))
}

/// Record every output of an attested build as non-reproducible in the catalog.
/// Refuses to downgrade a build that has already been verified reproducible.
pub(crate) fn mark_non_reproducible(
    repo: &Path,
    signing_key: &(impl KeySpecs + ?Sized),
    id: &str,
    reason: Option<&str>,
) -> Result<(String, Vec<String>)> {
    let publisher = exact_publisher(id)?;
    let record = ReproducibilityRecord::non_reproducible(reason.map(str::to_owned))?;
    Root::open(repo)?;
    let key = Publication::open(repo, signing_key)?;
    let _lock = lock_repo(repo)?;
    let current = publication_base(repo)?.context("repository has no published catalog")?;
    let mut catalog = publication_catalog(repo, publisher, &key, Some(&current))?;
    let admitted = admitted_build(repo, &catalog, id)?;
    let packages = attested_packages(&admitted.envelope)?;
    ensure!(
        packages.iter().any(|package| package == id),
        "admitted build does not produce {id}"
    );
    for package in &packages {
        let sibling = admitted_build(repo, &catalog, package)
            .with_context(|| format!("checking {package} from the same build"))?;
        ensure!(
            sibling.attestation == admitted.attestation,
            "{package} names a different build attestation than {id}"
        );
        if let Some(previous) = catalog.reproducibility.get(package) {
            ensure!(
                previous.status != ReproducibilityStatus::Reproducible,
                "{package} is already verified reproducible and cannot be downgraded"
            );
        }
    }
    let mut changed = false;
    for package in &packages {
        if catalog.reproducibility.get(package) != Some(&record) {
            catalog
                .reproducibility
                .insert(package.clone(), record.clone());
            changed = true;
        }
    }
    let hash = if changed {
        write_catalog(repo, catalog, &key)?
    } else {
        current
    };
    Ok((hash, packages))
}

/// List every active attested package in the current catalog with its
/// reproducibility status, optionally filtered by state.
pub(crate) fn list_reproducibility(
    repo: &Path,
    publisher: &str,
    trust_key: &Path,
    filter: Option<ReproducibilityState>,
) -> Result<Vec<ReproducibilityEntry>> {
    let anchor = read_trust_root(trust_key)?;
    let current = read_current(repo)?;
    let catalog = read_catalog(repo, &current, publisher, &anchor)?;
    let mut entries = Vec::new();
    for id in catalog.entries.keys() {
        let Some(attestation) = catalog.attestations.get(id) else {
            continue;
        };
        let (status, witness_key, reason) = match catalog.reproducibility.get(id) {
            None => (ReproducibilityState::Unverified, None, None),
            Some(record) => (
                match record.status {
                    ReproducibilityStatus::Reproducible => ReproducibilityState::Reproducible,
                    ReproducibilityStatus::NonReproducible => ReproducibilityState::NonReproducible,
                },
                record.witness_key.clone(),
                record.reason.clone(),
            ),
        };
        if filter.is_some_and(|wanted| wanted != status) {
            continue;
        }
        entries.push(ReproducibilityEntry {
            package: id.clone(),
            status,
            attestation: attestation.clone(),
            witness_key,
            reason,
        });
    }
    Ok(entries)
}

pub(in crate::repo) fn selected_catalog(
    repo: &Path,
    publisher: &str,
    anchor: &[u8],
    id: &str,
    pin: Option<&str>,
) -> Result<Catalog> {
    ensure!(
        exact_publisher(id)? == publisher,
        "package ID belongs to a different publisher"
    );
    let hash = match pin {
        Some(hash) => hash.to_owned(),
        None => read_current(repo)?,
    };
    read_catalog(repo, &hash, publisher, anchor)
}

/// The catalog record and admitted attestation of a published or withdrawn package.
struct Admitted<'a> {
    published: &'a str,
    attestation: &'a str,
    envelope: Vec<u8>,
}

impl Admitted<'_> {
    fn check(&self, evidence: &RebuildEvidence, id: &str) -> Result<()> {
        ensure!(
            evidence.published_manifest(id)? == self.published,
            "admitted build does not match the catalog manifest for {id}"
        );
        Ok(())
    }
}

fn admitted_build<'a>(repo: &Path, catalog: &'a Catalog, id: &str) -> Result<Admitted<'a>> {
    let (published, attestation) = catalog
        .package_record(id)
        .with_context(|| format!("no published package {id}"))?;
    let attestation = attestation.with_context(|| format!("no build attestation for {id}"))?;
    let envelope = read_object(repo, "attestations", attestation, ATTESTATION_LIMIT)?;
    Ok(Admitted {
        published: published.manifest_digest(),
        attestation,
        envelope,
    })
}

fn verify_artifacts(proto: &Root, artifacts: &BTreeMap<String, FileDigest>) -> Result<()> {
    let directories: BTreeSet<_> = artifacts
        .keys()
        .flat_map(|path| Path::new(path).ancestors().skip(1))
        .filter(|path| !path.as_os_str().is_empty())
        .collect();
    proto.walk(None, |path, _, info| {
        let declared = match FileType::from_raw_mode(info.st_mode) {
            FileType::Directory => directories.contains(Path::new(path)),
            FileType::RegularFile => artifacts.contains_key(path),
            _ => false,
        };
        ensure!(
            declared,
            "unexpected entry in rebuilt payload tree at {path}"
        );
        Ok(true)
    })?;
    for (path, expected) in artifacts {
        let mut file = proto
            .file(path)
            .with_context(|| format!("opening rebuilt payload {path}"))?;
        ensure!(
            file.metadata()?.len() == expected.size,
            "rebuilt payload length differs at {path}"
        );
        let sha256 = digest_reader(file.by_ref().take(expected.size.saturating_add(1)))?;
        ensure!(
            sha256 == expected.sha256 && file.metadata()?.len() == expected.size,
            "rebuilt payload digest differs at {path}"
        );
    }
    Ok(())
}
