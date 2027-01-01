//! Signed catalog data and the shared repository object store.

mod catalog;
pub(crate) use catalog::{
    Candidate, CandidateSnapshot, CatalogIndex, PackageInfo, archived_catalog_hash,
    candidate_snapshot, candidates, catalog_bytes, catalog_index, catalog_objects, catalog_shards,
    current_end_of_life, current_trust_root, decode_archived_catalog, export_locked_repository,
    list_obsoletions, load_catalog_packages, read_catalog, read_current_catalog,
    read_fresh_catalog, read_package, read_selected_catalog, read_verified_catalog,
    release_profile, snapshot, take_profile,
};
use catalog::{catalog_snapshot, map_packages, read_catalog_with_freshness, read_root};

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, Read, Write},
    num::NonZeroU64,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, ensure};
use aws_lc_rs::signature::{Ed25519KeyPair, ML_DSA_65_SIGNING, PqdsaKeyPair};
use rustix::fs::{FlockOperation, Mode, OFlags, flock, open};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::{
    attestation::BuildTrust,
    image::root::Root,
    kdl_format::parse_manifest,
    model::{
        Dependency, Manifest, Node, PackageSpec, Track, Version, copy_payload, digest,
        validate_digest, validate_name, validate_publisher, validate_summary,
    },
};

/// Limit for a self-contained catalog archive: a root and all of its shards.
pub(crate) const CATALOG_LIMIT: u64 = 512 * 1024 * 1024;
pub(crate) const MANIFEST_LIMIT: u64 = 32 * 1024 * 1024;
const FILE_INDEX_OBJECTS: &str = "file-indexes";
const FILE_INDEX_LIMIT: u64 = 64 * 1024 * 1024;
const TMPFILES_LIMIT: u64 = 1024 * 1024;
const PUBLISH_POLICY_LIMIT: u64 = 1024 * 1024;
const PUBLISH_RELEASE_LIMIT: u64 = 1024 * 1024;
const PUBLISH_POLICY: &str = "publish-policy.kdl";

mod evidence;
mod publish;

pub(crate) use evidence::{
    BuildAudit, BuildEvidence, BuildReceipt, audit_installed_builds, read_attestation,
};
pub(crate) use publish::{
    BuildWitness, PackageInput, PublishRequest, ReleaseInput, ReleaseMode, branch_catalog,
    enable_file_index, end_track, prune_withdrawals, publish_packages, publish_release,
    resign_catalog, widen_rollout, withdraw_package,
};
#[cfg(test)]
use publish::{Publication, publication_catalog, write_catalog};
#[cfg(test)]
pub(crate) use publish::{publish, publish_bundle, publish_release_default};
use publish::{rebuild, source_archive};

mod keys;
pub(crate) use keys::{
    ED25519_PUBLIC_KEY_LEN, ED25519_SPKI_PREFIX, ML_DSA_65_PUBLIC_KEY_LEN, ML_DSA_65_SPKI_PREFIX,
    PublicKey, is_valid_signature_len,
};
pub(crate) use keys::{KeySpecs, trust::TrustDraft};
pub(crate) use keys::{OtherSigners, Purpose, SigningKey, verify_signatures};
use keys::{
    Signers,
    trust::{self, TrustChain},
};
pub(crate) mod release;
mod shards;
pub(crate) use publish::{assign_git_version, lock_snapshot_series, profiles};
pub(crate) use rebuild::build_recipe;
pub(crate) use rebuild::{
    ReproducibilityState, export_rebuild_inputs, list_reproducibility, mark_non_reproducible,
    record_reproducible_rebuild, verify_rebuild,
};
pub(crate) use shards::{CATALOG_ROOT_LIMIT, SHARD_LIMIT, SHARD_OBJECTS};
use shards::{Shard, shard_of, shard_of_id};
#[cfg(any(fuzzing, test))]
pub(crate) use shards::{fuzz_root as fuzz_catalog_root, fuzz_shard as fuzz_catalog_shard};
pub(crate) use source_archive::{archive_build_sources, fetch_build_sources, has_source_archive};

/// A publisher catalog: the signed root fields and the records of the shards
/// that were loaded. Catalogs read for clients are always complete.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Catalog {
    publisher: String,
    track: Track,
    end_of_life: Option<Track>,
    entries: BTreeMap<String, CatalogEntry>,
    file_index: bool,
    attestations: BTreeMap<String, String>,
    attestations_required: bool,
    toolchains_verified: bool,
    build_inputs: BTreeMap<String, rebuild::Digests>,
    reproducibility: BTreeMap<String, rebuild::ReproducibilityRecord>,
    source_archives_required: bool,
    withdrawals: BTreeMap<String, Withdrawal>,
    retired: BTreeMap<String, Retired>,
    pruned_through: u64,
    sequence: u64,
    profiles_required: bool,
    obsoletions: BTreeMap<String, Version>,
    renames: BTreeMap<String, String>,
    trust: TrustChain,
    /// Every key of every trust root version in `trust`, once verified.
    trust_keys: BTreeSet<PublicKey>,
    /// SHA-256 of the version 1 trust root payload, once verified.
    trust_genesis: String,
    release_profiles: BTreeMap<String, ReleaseProfile>,
    layout: Layout,
}

fn slot<'g>(
    grouped: &'g mut BTreeMap<String, Shard>,
    layout: &Layout,
    publisher: &str,
    prefix: String,
) -> Result<&'g mut Shard> {
    ensure!(
        layout.loaded.contains_key(&prefix) || !layout.committed.contains_key(&prefix),
        "catalog shard {prefix} was changed without being loaded"
    );
    Ok(grouped
        .entry(prefix)
        .or_insert_with_key(|prefix| Shard::new(publisher, prefix)))
}

/// Which signed shards back the in-memory records.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct Layout {
    /// Shard digests committed by the root this catalog was read from.
    committed: BTreeMap<String, String>,
    /// Shards whose records were merged into the catalog.
    loaded: BTreeMap<String, Arc<Shard>>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReleaseProfile {
    pub architecture: String,
    pub facets: BTreeMap<String, bool>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub facet_overrides: BTreeSet<String>,
    pub companions: Vec<CatalogPin>,
    pub roots: BTreeMap<String, Version>,
    pub composition: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub elf_library_dirs: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub elf_symbol_versions: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub elf_require_declarations: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollout_percentage: Option<u8>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub advisories: Vec<ReleaseAdvisory>,
}

/// Standard VEX justification labels for `not_affected` advisories (CSAF 2.0 / OpenVEX).
pub(crate) const VEX_JUSTIFICATIONS: &[&str] = &[
    "component_not_present",
    "vulnerable_code_not_present",
    "vulnerable_code_cannot_be_controlled_by_adversary",
    "vulnerable_code_not_in_execute_path",
    "inline_mitigations_already_exist",
];

/// VEX lifecycle state of a signed release advisory.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AdvisoryStatus {
    #[default]
    Fixed,
    NotAffected,
    UnderInvestigation,
}

impl AdvisoryStatus {
    fn is_default(value: &Self) -> bool {
        *value == Self::Fixed
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Fixed => "fixed",
            Self::NotAffected => "not_affected",
            Self::UnderInvestigation => "under_investigation",
        }
    }

    pub(crate) fn parse_kdl(value: &str) -> Result<Self> {
        match value {
            "fixed" => Ok(Self::Fixed),
            "not_affected" | "not-affected" => Ok(Self::NotAffected),
            "under_investigation" | "under-investigation" => Ok(Self::UnderInvestigation),
            other => anyhow::bail!(
                "invalid advisory status {other:?} (expected fixed, not_affected, or under_investigation)"
            ),
        }
    }
}

/// Qualitative severity of a signed release advisory.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum AdvisorySeverity {
    Low,
    Medium,
    High,
    Critical,
}

impl AdvisorySeverity {
    pub(crate) fn parse_kdl(value: &str) -> Result<Self> {
        match value {
            "low" => Ok(Self::Low),
            "medium" => Ok(Self::Medium),
            "high" => Ok(Self::High),
            "critical" => Ok(Self::Critical),
            other => anyhow::bail!(
                "invalid advisory severity {other:?} (expected low, medium, high, or critical)"
            ),
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Critical => "critical",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReleaseAdvisory {
    pub id: String,
    pub package: String,
    pub publisher: String,
    #[serde(default, skip_serializing_if = "AdvisoryStatus::is_default")]
    pub status: AdvisoryStatus,
    pub affected: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fixed: Option<Version>,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cves: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub severity: Option<AdvisorySeverity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cvss: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub justification: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published: Option<String>,
}

pub(crate) fn validate_advisory_id(id: &str) -> Result<()> {
    ensure!(
        !id.is_empty()
            && id.len() <= 64
            && id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c)),
        "invalid advisory ID {id:?}"
    );
    Ok(())
}

pub(crate) fn is_valid_cve_id(id: &str) -> bool {
    let Some(rest) = id.strip_prefix("CVE-") else {
        return false;
    };
    let Some((year, number)) = rest.split_once('-') else {
        return false;
    };
    year.len() == 4
        && year.bytes().all(|b| b.is_ascii_digit())
        && number.len() >= 4
        && number.bytes().all(|b| b.is_ascii_digit())
}

pub(crate) fn validate_advisory_cve(id: &str) -> Result<()> {
    validate_advisory_id(id)?;
    if id.starts_with("CVE-") {
        ensure!(
            is_valid_cve_id(id),
            "invalid CVE identifier {id:?} (expected CVE-YYYY-NNNN+)"
        );
    }
    Ok(())
}

pub(crate) fn validate_advisory_cvss(cvss: &str) -> Result<()> {
    ensure!(
        !cvss.is_empty() && cvss.len() <= 128 && cvss.bytes().all(|c| (0x21..=0x7e).contains(&c)),
        "invalid advisory CVSS value {cvss:?}"
    );
    Ok(())
}

pub(crate) fn validate_advisory_justification(justification: &str) -> Result<()> {
    ensure!(
        VEX_JUSTIFICATIONS.contains(&justification),
        "invalid advisory VEX justification {justification:?} (expected one of: {})",
        VEX_JUSTIFICATIONS.join(", ")
    );
    Ok(())
}

pub(crate) fn validate_advisory_timestamp(value: &str) -> Result<()> {
    value
        .parse::<jiff::Timestamp>()
        .with_context(|| format!("invalid advisory RFC 3339 timestamp {value:?}"))?;
    Ok(())
}

impl ReleaseAdvisory {
    pub(crate) fn validate(&self) -> Result<()> {
        validate_advisory_id(&self.id)?;
        validate_name(&self.package).context("invalid advisory package")?;
        validate_publisher(&self.publisher).context("invalid advisory publisher")?;
        crate::model::validate_summary(&self.affected).context("invalid advisory range")?;
        if self.status == AdvisoryStatus::Fixed || self.affected != "*" {
            crate::model::VersionConstraint::parse(Some(&self.affected))?;
        }
        crate::model::validate_summary(&self.summary).context("invalid advisory summary")?;
        if let Some(action) = &self.action {
            crate::model::validate_summary(action).context("invalid advisory operator action")?;
        }
        ensure!(
            self.cves.len() <= 32,
            "advisory {} lists more than 32 external vulnerability IDs",
            self.id
        );
        let mut seen = BTreeSet::new();
        for cve in &self.cves {
            validate_advisory_cve(cve).with_context(|| format!("invalid CVE/alias ID {cve:?}"))?;
            ensure!(
                seen.insert(cve.as_str()),
                "duplicate vulnerability ID {cve:?} on advisory {}",
                self.id
            );
        }
        if let Some(cvss) = &self.cvss {
            validate_advisory_cvss(cvss)?;
        }
        if let Some(published) = &self.published {
            validate_advisory_timestamp(published)?;
        }
        match self.status {
            AdvisoryStatus::Fixed => {
                ensure!(
                    self.fixed.is_some(),
                    "fixed advisory {} for {} is missing its fixed version",
                    self.id,
                    self.package
                );
                ensure!(
                    self.justification.is_none(),
                    "advisory {} justification is only valid when status is not_affected",
                    self.id
                );
            }
            AdvisoryStatus::NotAffected => {
                ensure!(
                    self.fixed.is_none(),
                    "not_affected advisory {} for {} must not set a fixed version",
                    self.id,
                    self.package
                );
                if let Some(justification) = &self.justification {
                    validate_advisory_justification(justification)?;
                }
            }
            AdvisoryStatus::UnderInvestigation => {
                ensure!(
                    self.fixed.is_none(),
                    "under_investigation advisory {} for {} must not set a fixed version",
                    self.id,
                    self.package
                );
                ensure!(
                    self.justification.is_none(),
                    "advisory {} justification is only valid when status is not_affected",
                    self.id
                );
            }
        }
        Ok(())
    }
}

impl ReleaseProfile {
    pub(crate) fn check_image<'a>(
        &self,
        name: &str,
        selection: crate::model::Selection<'_>,
        companions: impl IntoIterator<Item = &'a str>,
    ) -> Result<()> {
        ensure!(
            self.architecture == selection.arch && &self.facets == selection.facets,
            "image architecture or facets differ from signed release profile {name}"
        );
        ensure!(
            self.companions
                .iter()
                .map(|pin| pin.publisher.as_str())
                .eq(companions),
            "image publisher order differs from signed release profile {name}"
        );
        Ok(())
    }

    fn validate_composition(&self, name: &str, catalog: &Catalog) -> Result<()> {
        ensure!(
            !self.composition.is_empty() && !self.roots.is_empty(),
            "signed profile {name} requires a recorded composition and roots"
        );
        if let Some(percentage) = self.rollout_percentage {
            ensure!(
                percentage <= 100,
                "signed profile {name} requires a rollout percentage from 0 to 100"
            );
        }
        for (package, manifest) in &self.composition {
            validate_name(package)?;
            validate_digest(manifest)?;
        }
        for (root, version) in &self.roots {
            validate_name(root)?;
            let id = format!("cps://{}/{root}@{version}", catalog.publisher);
            let entry = catalog.entries.get(&id).with_context(|| {
                format!("signed profile {name} references unavailable root {root}@{version}")
            })?;
            ensure!(
                entry.supports_architecture(&self.architecture),
                "signed profile {name} has an incompatible architecture for root {root}@{version}"
            );
            ensure!(
                self.composition.get(root).map(String::as_str) == Some(entry.manifest_digest()),
                "signed profile {name} has a different manifest for root {root}@{version}"
            );
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CatalogPin {
    pub publisher: String,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_trust: Option<BuildTrust>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lineage: Option<CatalogLineage>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct CatalogLineage {
    /// SHA-256 of the companion's version 1 trust root payload.
    trust_root_sha256: String,
    sequence: u64,
}

impl CatalogLineage {
    fn new(catalog: &Catalog) -> Self {
        Self {
            trust_root_sha256: catalog.trust_genesis.clone(),
            sequence: catalog.sequence,
        }
    }
}

impl CatalogPin {
    pub(crate) fn primary(publisher: String, sha256: String) -> Self {
        Self {
            publisher,
            sha256,
            build_trust: None,
            lineage: None,
        }
    }

    fn read(&self, repo: &Path, publisher: &str, key: &[u8]) -> Result<Catalog> {
        ensure!(
            self.publisher == publisher,
            "pinned publisher differs from {publisher}"
        );
        let catalog = read_catalog(repo, &self.sha256, publisher, key)?;
        self.check_lineage(&catalog)?;
        Ok(catalog)
    }

    fn check_lineage(&self, catalog: &Catalog) -> Result<()> {
        if let Some(lineage) = &self.lineage {
            ensure!(
                lineage == &CatalogLineage::new(catalog),
                "signed companion lineage differs from catalog {} for {}",
                self.sha256,
                self.publisher
            );
        }
        Ok(())
    }

    pub(crate) fn check_archive(&self, catalog: &Catalog, hash: &str) -> Result<()> {
        ensure!(
            self.publisher == catalog.publisher && self.sha256 == hash,
            "archived catalog for {} differs from the signed profile pin",
            self.publisher
        );
        self.check_lineage(catalog)
    }

    pub(crate) fn snapshot(&self, repo: &Path, publisher: &str, key: &[u8]) -> Result<Snapshot> {
        let catalog = self.read(repo, publisher, key)?;
        catalog_snapshot(repo, catalog, &self.sha256)
    }

    pub(crate) fn candidates(
        &self,
        repo: &Path,
        publisher: &str,
        key: &[u8],
    ) -> Result<CandidateSnapshot> {
        let catalog = self.read(repo, publisher, key)?;
        candidate_snapshot(repo, catalog, self.sha256.clone())
    }
}

impl Catalog {
    pub(crate) fn checkpoint(&self, catalog: String) -> CatalogCheckpoint {
        CatalogCheckpoint {
            catalog,
            track: self.track.clone(),
            sequence: self.sequence,
            trust: self.trust.clone(),
        }
    }

    pub(crate) fn track(&self) -> &Track {
        &self.track
    }

    /// The version of each package an image of this catalog would get: the
    /// one a signed `profile` composition names, or else the newest active
    /// one.
    pub(crate) fn offered_versions(
        &self,
        profile: Option<&ReleaseProfile>,
    ) -> Result<BTreeMap<&str, Version>> {
        let mut offered = BTreeMap::<&str, Version>::new();
        for (id, entry) in &self.entries {
            let spec = PackageSpec::parse(id)?;
            let version = spec.version.context("catalog entry without a version")?;
            match profile.and_then(|profile| profile.composition.get(spec.name)) {
                Some(digest) if digest != entry.manifest_digest() => {}
                Some(_) => {
                    offered.insert(spec.name, version);
                }
                None => {
                    if offered
                        .get(spec.name)
                        .is_none_or(|seen| seen.semantic() < version.semantic())
                    {
                        offered.insert(spec.name, version);
                    }
                }
            }
        }
        Ok(offered)
    }

    /// The track that replaces this one, once the publisher ends it.
    #[cfg(test)]
    pub(crate) fn end_of_life(&self) -> Option<&Track> {
        self.end_of_life.as_ref()
    }

    fn empty(publisher: &str) -> Self {
        Self {
            publisher: publisher.to_owned(),
            track: Track::default(),
            end_of_life: None,
            entries: BTreeMap::new(),
            file_index: false,
            attestations: BTreeMap::new(),
            attestations_required: false,
            toolchains_verified: false,
            build_inputs: BTreeMap::new(),
            reproducibility: BTreeMap::new(),
            source_archives_required: false,
            withdrawals: BTreeMap::new(),
            retired: BTreeMap::new(),
            pruned_through: 0,
            sequence: 0,
            profiles_required: false,
            obsoletions: BTreeMap::new(),
            renames: BTreeMap::new(),
            trust: TrustChain::default(),
            trust_keys: BTreeSet::new(),
            trust_genesis: String::new(),
            release_profiles: BTreeMap::new(),
            layout: Layout::default(),
        }
    }

    pub(crate) fn sequence(&self) -> u64 {
        self.sequence
    }

    pub(crate) fn release_profile(&self, name: &str) -> Option<&ReleaseProfile> {
        self.release_profiles.get(name)
    }

    pub(crate) fn attestation_digest(&self, id: &str) -> Option<&str> {
        self.attestations.get(id).map(String::as_str)
    }

    /// True when the publisher has never published a package.
    fn is_unpublished(&self) -> bool {
        self.layout.committed.is_empty()
            && self.entries.is_empty()
            && self.withdrawals.is_empty()
            && self.retired.is_empty()
    }

    fn is_complete(&self) -> bool {
        self.layout
            .committed
            .keys()
            .all(|prefix| self.layout.loaded.contains_key(prefix))
    }

    /// The shard and file index objects of a complete catalog.
    fn metadata_objects(&self) -> Vec<(&'static str, String, u64)> {
        let mut objects = Vec::new();
        for (prefix, hash) in &self.layout.committed {
            objects.push((SHARD_OBJECTS, hash.clone(), SHARD_LIMIT));
            if let Some(index) = self
                .layout
                .loaded
                .get(prefix)
                .and_then(|shard| shard.file_index.as_ref())
            {
                objects.push((FILE_INDEX_OBJECTS, index.clone(), FILE_INDEX_LIMIT));
            }
        }
        objects
    }

    fn file_indexes(&self) -> Vec<String> {
        self.layout
            .loaded
            .values()
            .filter_map(|shard| shard.file_index.clone())
            .collect()
    }

    /// Write the shards whose records changed and return the root to sign.
    fn commit(&mut self, repo: &Path) -> Result<shards::Root> {
        let mut grouped = BTreeMap::<String, Shard>::new();
        let publisher = self.publisher.clone();
        for (id, entry) in &self.entries {
            slot(&mut grouped, &self.layout, &publisher, shard_of_id(id)?)?
                .entries
                .insert(id.clone(), entry.clone());
        }
        for (id, hash) in &self.attestations {
            slot(&mut grouped, &self.layout, &publisher, shard_of_id(id)?)?
                .attestations
                .insert(id.clone(), hash.clone());
        }
        for (id, inputs) in &self.build_inputs {
            slot(&mut grouped, &self.layout, &publisher, shard_of_id(id)?)?
                .build_inputs
                .insert(id.clone(), inputs.clone());
        }
        for (id, record) in &self.reproducibility {
            slot(&mut grouped, &self.layout, &publisher, shard_of_id(id)?)?
                .reproducibility
                .insert(id.clone(), record.clone());
        }
        for (id, record) in &self.withdrawals {
            slot(&mut grouped, &self.layout, &publisher, shard_of_id(id)?)?
                .withdrawals
                .insert(id.clone(), record.clone());
        }
        for (id, record) in &self.retired {
            slot(&mut grouped, &self.layout, &publisher, shard_of_id(id)?)?
                .retired
                .insert(id.clone(), record.clone());
        }
        for (name, cutoff) in &self.obsoletions {
            slot(&mut grouped, &self.layout, &publisher, shard_of(name))?
                .obsoletions
                .insert(name.clone(), cutoff.clone());
        }
        let loaded = std::mem::take(&mut self.layout.loaded);
        for prefix in loaded.keys() {
            grouped
                .entry(prefix.clone())
                .or_insert_with(|| Shard::new(&publisher, prefix));
        }
        for (prefix, mut shard) in grouped {
            let previous = loaded.get(&prefix);
            if shard.is_empty() {
                self.layout.committed.remove(&prefix);
                continue;
            }
            if self.file_index {
                shard.file_index = index_shard(repo, previous.map(Arc::as_ref), &shard)?;
            }
            if let Some(previous) = previous.filter(|previous| ***previous == shard) {
                self.layout.loaded.insert(prefix, previous.clone());
                continue;
            }
            let bytes = shard.encode()?;
            let hash = store(repo, SHARD_OBJECTS, &bytes)?;
            let shard = Arc::new(shard);
            shards::remember(&hash, shard.clone(), bytes.len() as u64);
            self.layout.committed.insert(prefix.clone(), hash);
            self.layout.loaded.insert(prefix, shard);
        }
        Ok(shards::Root {
            format: shards::ROOT_FORMAT,
            publisher: self.publisher.clone(),
            track: self.track.clone(),
            sequence: self.sequence,
            end_of_life: self.end_of_life.clone(),
            shards: self.layout.committed.clone(),
            file_index: self.file_index,
            attestations_required: self.attestations_required,
            toolchains_verified: self.toolchains_verified,
            source_archives_required: self.source_archives_required,
            profiles_required: self.profiles_required,
            pruned_through: self.pruned_through,
            renames: self.renames.clone(),
            trust: self.trust.clone(),
            release_profiles: self.release_profiles.clone(),
        })
    }

    /// Merge more of the committed shards into the catalog.
    fn load_shards(
        &mut self,
        prefixes: impl IntoIterator<Item = String>,
        mut read: impl FnMut(&str) -> Result<Arc<Shard>>,
    ) -> Result<()> {
        for prefix in prefixes {
            if self.layout.loaded.contains_key(&prefix) {
                continue;
            }
            let Some(hash) = self.layout.committed.get(&prefix).cloned() else {
                continue;
            };
            let shard = read(&hash)?;
            self.merge_shard(&prefix, &shard)
                .with_context(|| format!("checking catalog shard {hash}"))?;
            self.layout.loaded.insert(prefix, shard);
        }
        Ok(())
    }

    fn load_all(&mut self, repo: &Path) -> Result<()> {
        let missing: Vec<(String, String)> = self
            .layout
            .committed
            .iter()
            .filter(|(prefix, _)| !self.layout.loaded.contains_key(*prefix))
            .map(|(prefix, hash)| (prefix.clone(), hash.clone()))
            .collect();
        if !missing.is_empty() {
            let dir = crate::io_util::RepoDir::open(repo)?;
            let loaded = crate::parallel::map(&missing, |(prefix, hash)| {
                let bytes = read_object_from(&dir, SHARD_OBJECTS, hash, SHARD_LIMIT)?;
                let shard = shards::decode_shard(&bytes, hash)?;
                Ok((prefix.clone(), hash.clone(), shard))
            })?;
            for (prefix, hash, shard) in loaded {
                self.merge_shard(&prefix, &shard)
                    .with_context(|| format!("checking catalog shard {hash}"))?;
                self.layout.loaded.insert(prefix, shard);
            }
        }
        self.validate_complete()
    }

    /// Load the shards that hold these package names and every rename record.
    fn load_names<'a>(
        &mut self,
        repo: &Path,
        names: impl IntoIterator<Item = &'a str>,
    ) -> Result<()> {
        let mut prefixes: BTreeSet<_> = names.into_iter().map(shard_of).collect();
        for (name, to) in &self.renames {
            prefixes.insert(shard_of(name));
            prefixes.insert(shard_of(to));
        }
        self.load_shards(prefixes, |hash| shards::read_shard(repo, hash))
    }

    /// Check one shard against its root and add its records.
    fn merge_shard(&mut self, prefix: &str, shard: &Shard) -> Result<()> {
        ensure!(
            shard.publisher == self.publisher && shard.prefix == prefix,
            "catalog shard belongs to another publisher or prefix"
        );
        let publisher = self.publisher.as_str();
        for (id, entry) in &shard.entries {
            let spec = PackageSpec::parse(id)?;
            let version = spec
                .version
                .with_context(|| format!("catalog entry {id} has no version"))?;
            ensure!(
                shard
                    .obsoletions
                    .get(spec.name)
                    .is_none_or(|cutoff| version.semantic() > cutoff.semantic()),
                "catalog advertises obsolete package {id}"
            );
            ensure!(
                !self.attestations_required || shard.attestations.contains_key(id),
                "protected catalog contains a package without build evidence"
            );
            entry.validate()?;
        }
        for (name, cutoff) in &shard.obsoletions {
            let id = format!("cps://{publisher}/{name}@{cutoff}");
            ensure!(
                !shard.withdrawals.contains_key(&id) && !shard.retired.contains_key(&id),
                "obsoletion for {name} reuses a published version"
            );
        }
        for (id, digest) in &shard.attestations {
            validate_digest(digest)?;
            ensure!(
                shard.entries.contains_key(id),
                "attestation for absent package {id}"
            );
        }
        for (id, withdrawal) in &shard.withdrawals {
            ensure!(
                !shard.entries.contains_key(id) && withdrawal.sequence <= self.sequence,
                "invalid withdrawal for {id}"
            );
            withdrawal.manifest.validate()?;
            ensure!(
                !self.toolchains_verified || withdrawal.attestation.is_some(),
                "toolchain-verified catalog withdrew a package without build evidence"
            );
            if let Some(digest) = &withdrawal.attestation {
                validate_digest(digest)?;
            }
        }
        for (id, retired) in &shard.retired {
            ensure!(
                retired.withdrawn <= self.pruned_through,
                "retired package {id} was withdrawn after the pruning cutoff"
            );
        }
        for (id, inputs) in &shard.build_inputs {
            let attested = shard.attestations.contains_key(id)
                || shard
                    .withdrawals
                    .get(id)
                    .is_some_and(|withdrawal| withdrawal.attestation.is_some());
            ensure!(
                self.attestations_required && attested,
                "rebuild inputs require an admitted build attestation for {id}"
            );
            for (hash, _) in inputs.objects() {
                validate_digest(hash).context("invalid rebuild input digest")?;
            }
        }
        for (id, record) in &shard.reproducibility {
            let attested = shard.attestations.contains_key(id)
                || shard
                    .withdrawals
                    .get(id)
                    .is_some_and(|withdrawal| withdrawal.attestation.is_some());
            ensure!(
                attested,
                "reproducibility status requires an admitted build attestation for {id}"
            );
            record.validate()?;
        }
        if self.source_archives_required {
            for id in shard.entries.keys().chain(shard.withdrawals.keys()) {
                ensure!(
                    shard
                        .build_inputs
                        .get(id)
                        .is_some_and(|inputs| inputs.sources_archived),
                    "protected catalog requires a source archive for {id}"
                );
            }
        }
        fn extend<T: Clone>(map: &mut BTreeMap<String, T>, records: &BTreeMap<String, T>) {
            map.extend(
                records
                    .iter()
                    .map(|(id, record)| (id.clone(), record.clone())),
            );
        }
        extend(&mut self.entries, &shard.entries);
        extend(&mut self.attestations, &shard.attestations);
        extend(&mut self.build_inputs, &shard.build_inputs);
        extend(&mut self.reproducibility, &shard.reproducibility);
        extend(&mut self.withdrawals, &shard.withdrawals);
        extend(&mut self.retired, &shard.retired);
        extend(&mut self.obsoletions, &shard.obsoletions);
        Ok(())
    }

    /// Checks that span shards, run once every shard is loaded.
    fn validate_complete(&self) -> Result<()> {
        ensure!(self.is_complete(), "catalog shards are incomplete");
        // The packages of one build share its attestation. Each package's
        // verification checks that the statement names it and its exact manifest.
        self.rename_targets()?;
        for (name, profile) in &self.release_profiles {
            profile.validate_composition(name, self)?;
        }
        Ok(())
    }

    fn package_record(&self, id: &str) -> Option<(&CatalogEntry, Option<&str>)> {
        if let Some(entry) = self.entries.get(id) {
            Some((entry, self.attestations.get(id).map(String::as_str)))
        } else {
            let withdrawn = self.withdrawals.get(id)?;
            Some((&withdrawn.manifest, withdrawn.attestation.as_deref()))
        }
    }

    pub(crate) fn is_withdrawn(&self, id: &str) -> bool {
        self.withdrawals.contains_key(id) || self.retired.contains_key(id)
    }

    /// Withdraw the active packages that `newer`, a later catalog of the
    /// same publisher, withdraws or retires: a request that keeps reading
    /// this catalog still honors newer withdrawals. Their build evidence
    /// stays, so installed copies still verify against this catalog.
    pub(crate) fn apply_withdrawals(&mut self, newer: &Self) {
        for (id, withdrawal) in &newer.withdrawals {
            if self.entries.remove(id).is_some() {
                self.withdrawals.insert(id.clone(), withdrawal.clone());
            }
        }
        for (id, retired) in &newer.retired {
            if self.entries.remove(id).is_some() {
                self.retired.insert(id.clone(), retired.clone());
            }
        }
    }

    fn check_source_archives(&self) -> Result<()> {
        if self.source_archives_required {
            ensure!(
                self.attestations_required,
                "source archive protection requires signed build evidence"
            );
            for id in self.entries.keys().chain(self.withdrawals.keys()) {
                ensure!(
                    self.build_inputs
                        .get(id)
                        .is_some_and(|inputs| inputs.sources_archived),
                    "protected catalog requires a source archive for {id}"
                );
            }
        }
        Ok(())
    }

    pub(crate) fn is_active(&self, id: &str) -> bool {
        self.entries.contains_key(id)
    }

    /// Whether the catalog has a record of the package ID: active,
    /// withdrawn, or retired.
    pub(crate) fn has_record(&self, id: &str) -> bool {
        self.package_record(id).is_some() || self.retired.contains_key(id)
    }

    pub(crate) fn check_installed(&self, package: &Published) -> Result<Option<&str>> {
        let id = package.manifest.id();
        if let Some(retired) = self.retired.get(&id) {
            // Pruned history keeps the manifest binding, not the build evidence.
            ensure!(
                retired.manifest == package.sha256,
                "installed manifest digest differs from the signed catalog"
            );
            return Ok(None);
        }
        let (entry, attestation) = self
            .package_record(&id)
            .context("package is absent from the signed catalog")?;
        ensure!(
            entry.manifest_digest() == package.sha256,
            "installed manifest digest differs from the signed catalog"
        );
        entry.check_manifest(&package.manifest)?;
        Ok(attestation)
    }

    /// The newest trust root version the catalog is signed under.
    pub(crate) fn latest_trust_root(&self) -> Result<Vec<u8>> {
        self.trust
            .versions()
            .last()
            .context("catalog carries no trust root")?
            .encode()
    }

    /// Every root and catalog key in the catalog's verified trust history.
    pub(crate) fn publisher_keys(&self) -> Vec<PublicKey> {
        self.trust_keys.iter().cloned().collect()
    }

    fn take_build_evidence(&mut self, hash: &str) -> Result<BuildEvidence> {
        let publisher_keys = self.publisher_keys();
        let mut attestations = std::mem::take(&mut self.attestations);
        attestations.extend(
            self.withdrawals
                .iter()
                .filter_map(|(id, withdrawn)| Some((id.clone(), withdrawn.attestation.clone()?))),
        );
        Ok(BuildEvidence {
            attestations,
            publisher_keys,
            history: CatalogCheckpoint {
                catalog: hash.to_owned(),
                track: self.track.clone(),
                sequence: self.sequence,
                trust: std::mem::take(&mut self.trust),
            },
        })
    }

    fn withdraw(&mut self, id: &str) -> Result<bool> {
        if self.is_withdrawn(id) {
            return Ok(false);
        }
        let manifest = self
            .entries
            .remove(id)
            .with_context(|| format!("no published package {id}"))?;
        let attestation = self.attestations.remove(id);
        self.withdrawals.insert(
            id.to_owned(),
            Withdrawal {
                manifest,
                attestation,
                sequence: self.next_sequence()?.get(),
            },
        );
        Ok(true)
    }

    /// Replace withdrawal records from catalogs up to `through` with compact
    /// tombstones. Records that a signed profile composition names are kept.
    fn prune_withdrawals(&mut self, through: u64) -> Result<usize> {
        ensure!(
            through >= self.pruned_through,
            "pruning cutoff must not move back from sequence {}",
            self.pruned_through
        );
        ensure!(
            through <= self.sequence,
            "pruning cutoff is beyond the current catalog sequence {}",
            self.sequence
        );
        let referenced: BTreeSet<_> = self
            .release_profiles
            .values()
            .flat_map(|profile| profile.composition.values())
            .collect();
        let pruned: Vec<_> = self
            .withdrawals
            .iter()
            .filter(|(_, record)| {
                record.sequence <= through && !referenced.contains(&record.manifest.0.manifest)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in &pruned {
            let record = self.withdrawals.remove(id).expect("selected withdrawal");
            self.build_inputs.remove(id);
            self.reproducibility.remove(id);
            self.retired.insert(
                id.clone(),
                Retired {
                    manifest: record.manifest.manifest_digest().to_owned(),
                    withdrawn: record.sequence,
                },
            );
        }
        self.pruned_through = through;
        Ok(pruned.len())
    }

    fn obsolete(&mut self, id: &str) -> Result<bool> {
        let spec = PackageSpec::parse(id)?;
        ensure!(
            spec.publisher == Some(&self.publisher),
            "obsoletion belongs to a different publisher"
        );
        ensure!(
            !self.renames.contains_key(spec.name),
            "cannot change the signed rename cutoff for {}",
            spec.name
        );
        let cutoff = spec.version.context("obsoletion requires a version")?;
        if let Some(previous) = self.obsoletions.get(spec.name) {
            ensure!(
                cutoff.semantic() >= previous.semantic(),
                "obsoletion must advance the cutoff for {}",
                spec.name
            );
            if cutoff.semantic() == previous.semantic() {
                return Ok(false);
            }
        }
        let prefix = format!("cps://{}/{}@", self.publisher, spec.name);
        let active = self
            .entries
            .range(prefix.clone()..)
            .map(|(id, _)| id)
            .take_while(|id| id.starts_with(&prefix))
            .cloned()
            .collect::<Vec<_>>();
        let retired = self
            .withdrawals
            .range(prefix.clone()..)
            .map(|(id, _)| id)
            .take_while(|id| id.starts_with(&prefix))
            .chain(
                self.retired
                    .range(prefix.clone()..)
                    .map(|(id, _)| id)
                    .take_while(|id| id.starts_with(&prefix)),
            );
        ensure!(
            !active.is_empty() || retired.clone().next().is_some(),
            "no published versions to obsolete for {}",
            spec.name
        );
        for previous in active.iter().chain(retired) {
            let version = PackageSpec::parse(previous)?
                .version
                .context("published package has no version")?;
            ensure!(
                cutoff.semantic() > version.semantic(),
                "obsoletion {id} must be newer than {previous}"
            );
        }
        for previous in active {
            self.withdraw(&previous)?;
        }
        self.obsoletions.insert(spec.name.to_owned(), cutoff);
        Ok(true)
    }

    fn rename(&mut self, id: &str, to: String) -> Result<bool> {
        let spec = PackageSpec::parse(id)?;
        if let Some(existing) = self.renames.get(spec.name) {
            ensure!(
                existing == &to,
                "cannot change the signed rename for {}",
                spec.name
            );
            ensure!(
                self.obsoletions.get(spec.name) == spec.version.as_ref(),
                "cannot change the signed rename cutoff for {}",
                spec.name
            );
            return Ok(false);
        }
        self.obsolete(id)?;
        self.renames.insert(spec.name.to_owned(), to);
        Ok(true)
    }

    pub(crate) fn rename_targets(&self) -> Result<BTreeMap<String, String>> {
        if self.renames.is_empty() {
            return Ok(BTreeMap::new());
        }
        let active = self
            .entries
            .keys()
            .map(|id| Ok(PackageSpec::parse(id)?.name))
            .collect::<Result<BTreeSet<_>>>()?;
        let mut published = active.clone();
        for id in self.withdrawals.keys().chain(self.retired.keys()) {
            published.insert(PackageSpec::parse(id)?.name);
        }
        for (name, to) in &self.renames {
            validate_name(name)?;
            validate_name(to)?;
            let cutoff = self
                .obsoletions
                .get(name)
                .with_context(|| format!("rename of {name} has no obsoletion cutoff"))?;
            ensure!(
                !active.contains(name.as_str()),
                "renamed package {name} is still published"
            );
            let prefix = format!("cps://{}/{name}@", self.publisher);
            let mut withdrawn = self
                .withdrawals
                .range(prefix.clone()..)
                .map(|(id, _)| id)
                .take_while(|id| id.starts_with(&prefix))
                .chain(
                    self.retired
                        .range(prefix.clone()..)
                        .map(|(id, _)| id)
                        .take_while(|id| id.starts_with(&prefix)),
                )
                .peekable();
            ensure!(
                withdrawn.peek().is_some(),
                "no published versions to rename for {name}"
            );
            for id in withdrawn {
                ensure!(
                    PackageSpec::parse(id)?
                        .version
                        .is_some_and(|version| version.semantic() < cutoff.semantic()),
                    "rename cutoff for {name} must be newer than {id}"
                );
            }
        }
        let mut resolved = BTreeMap::<&str, &str>::new();
        for name in self.renames.keys() {
            let mut chain = BTreeSet::new();
            let mut target = name.as_str();
            while let Some(to) = self.renames.get(target) {
                if let Some(&terminal) = resolved.get(target) {
                    target = terminal;
                    break;
                }
                ensure!(
                    chain.insert(target),
                    "package rename cycle involving {target}"
                );
                target = to;
            }
            ensure!(
                published.contains(target),
                "rename of {name} has no published successor {target}"
            );
            resolved.extend(chain.into_iter().map(|name| (name, target)));
        }
        Ok(resolved
            .into_iter()
            .map(|(name, to)| (name.to_owned(), to.to_owned()))
            .collect())
    }

    pub(crate) fn check_successor(&self, next: &Self) -> Result<()> {
        ensure!(
            next.track == self.track,
            "release moves the catalog from track {} to track {}",
            self.track,
            next.track
        );
        ensure!(
            self.end_of_life.is_none() || next.end_of_life == self.end_of_life,
            "release revokes or changes the end of life of track {}",
            self.track
        );
        check_catalog_sequence(self.sequence, next.sequence)?;
        self.trust.check_successor(&next.trust)?;
        ensure!(
            !self.file_index || next.file_index,
            "release drops the publisher's file index"
        );
        ensure!(
            next.pruned_through >= self.pruned_through,
            "release moves the withdrawal pruning cutoff back"
        );
        ensure!(
            !self.attestations_required || next.attestations_required,
            "release disables the publisher's build evidence requirement"
        );
        ensure!(
            !self.toolchains_verified || next.toolchains_verified,
            "release disables the publisher's toolchain verification requirement"
        );
        ensure!(
            !self.source_archives_required || next.source_archives_required,
            "release disables the publisher's source archive requirement"
        );
        ensure!(
            !next.toolchains_verified || self.toolchains_verified || self.is_unpublished(),
            "release claims toolchain verification after packages were published"
        );
        ensure!(
            !self.profiles_required || next.profiles_required,
            "release disables the publisher's composition profile requirement"
        );
        ensure!(
            self.release_profiles.is_empty() || !next.release_profiles.is_empty(),
            "release drops signed composition profiles"
        );
        self.check_profile_guards(&next.release_profiles)?;
        // A withdrawal may only become a tombstone through the signed pruning
        // cutoff, and a tombstone keeps the manifest it replaced.
        let pruned = |id: &str, manifest: &str, withdrawn: std::ops::RangeInclusive<u64>| {
            next.retired.get(id).is_some_and(|retired| {
                retired.manifest == manifest
                    && withdrawn.contains(&retired.withdrawn)
                    && retired.withdrawn <= next.pruned_through
            })
        };
        for (id, record) in &self.withdrawals {
            ensure!(
                next.withdrawals.get(id) == Some(record)
                    || pruned(
                        id,
                        record.manifest.manifest_digest(),
                        record.sequence..=record.sequence
                    ),
                "release drops or changes the withdrawal for {id}"
            );
        }
        for (id, retired) in &self.retired {
            ensure!(
                next.retired.get(id) == Some(retired),
                "release drops or changes the retired record for {id}"
            );
        }
        for (name, cutoff) in &self.obsoletions {
            ensure!(
                next.obsoletions
                    .get(name)
                    .is_some_and(|next| next.semantic() >= cutoff.semantic()),
                "release drops or lowers the obsoletion for {name}"
            );
        }
        for (name, to) in &self.renames {
            ensure!(
                next.renames.get(name) == Some(to)
                    && next.obsoletions.get(name) == self.obsoletions.get(name),
                "release drops or changes the signed rename for {name}"
            );
        }
        for (id, manifest) in &self.entries {
            if pruned(
                id,
                manifest.manifest_digest(),
                self.sequence.saturating_add(1)..=u64::MAX,
            ) {
                continue;
            }
            let (next_manifest, next_attestation) = match next.withdrawals.get(id) {
                Some(record) => (Some(&record.manifest), record.attestation.as_ref()),
                None => (next.entries.get(id), next.attestations.get(id)),
            };
            ensure!(
                next_manifest == Some(manifest),
                "release drops or changes the published manifest for {id}"
            );
            if let Some(attestation) = self.attestations.get(id) {
                ensure!(
                    next_attestation == Some(attestation),
                    "release drops or changes the build attestation for {id}"
                );
            }
        }
        for (id, inputs) in &self.build_inputs {
            ensure!(
                next.retired.contains_key(id)
                    || next
                        .build_inputs
                        .get(id)
                        .is_some_and(|next| inputs.preserved_by(next)),
                "release drops or changes the rebuild inputs for {id}"
            );
        }
        for (id, record) in &self.reproducibility {
            ensure!(
                next.retired.contains_key(id)
                    || next
                        .reproducibility
                        .get(id)
                        .is_some_and(|next| record.preserved_by(next)),
                "release drops or downgrades the reproducibility status for {id}"
            );
        }
        if !self.build_inputs.is_empty() {
            for id in next.entries.keys().chain(next.withdrawals.keys()) {
                ensure!(
                    self.package_record(id).is_some() || next.build_inputs.contains_key(id),
                    "release omits rebuild inputs for new package {id}"
                );
            }
        }
        Ok(())
    }

    fn check_profile_guards(&self, profiles: &BTreeMap<String, ReleaseProfile>) -> Result<()> {
        for (name, profile) in &self.release_profiles {
            let next = profiles.get(name);
            if !profile.elf_library_dirs.is_empty() {
                let next = next
                    .filter(|next| !next.elf_library_dirs.is_empty())
                    .with_context(|| {
                        format!("release drops ELF checking for signed profile {name}")
                    })?;
                ensure!(
                    !profile.elf_symbol_versions || next.elf_symbol_versions,
                    "release drops ELF symbol version checking for signed profile {name}"
                );
                ensure!(
                    !profile.elf_require_declarations || next.elf_require_declarations,
                    "release drops ELF dependency declaration checking for signed profile {name}"
                );
            }
            if !profile.roots.is_empty() {
                let next = next
                    .filter(|next| !next.roots.is_empty())
                    .with_context(|| {
                        format!("release drops the composition roots for signed profile {name}")
                    })?;
                ensure!(
                    profile.architecture == next.architecture
                        && profile.facets == next.facets
                        && profile
                            .companions
                            .iter()
                            .map(|pin| &pin.publisher)
                            .eq(next.companions.iter().map(|pin| &pin.publisher)),
                    "release changes image configuration for signed profile {name}"
                );
            }
            ensure!(
                profile.composition.is_empty()
                    || next.is_some_and(|next| !next.composition.is_empty()),
                "release drops the checked composition for signed profile {name}"
            );
            for pin in &profile.companions {
                let candidate = next.and_then(|next| {
                    next.companions
                        .iter()
                        .find(|next| next.publisher == pin.publisher)
                });
                if pin.build_trust.is_some() {
                    ensure!(
                        candidate.is_some_and(|next| next.build_trust.is_some()),
                        "release drops companion build trust for {} in signed profile {name}",
                        pin.publisher
                    );
                }
                if let Some(previous) = &pin.lineage {
                    let (candidate, lineage) = candidate
                        .and_then(|pin| pin.lineage.as_ref().map(|lineage| (pin, lineage)))
                        .with_context(|| {
                            format!(
                                "release drops companion lineage for {} in signed profile {name}",
                                pin.publisher
                            )
                        })?;
                    ensure!(
                        previous.trust_root_sha256 == lineage.trust_root_sha256,
                        "release changes companion trust anchor for {} in signed profile {name}",
                        pin.publisher
                    );
                    ensure!(
                        if candidate.sha256 == pin.sha256 {
                            lineage.sequence == previous.sequence
                        } else {
                            lineage.sequence > previous.sequence
                        },
                        "companion catalog rollback or fork for {} in signed profile {name}",
                        pin.publisher
                    );
                }
            }
        }
        Ok(())
    }

    fn validate_profile_build_trust(&self) -> Result<()> {
        for pin in self
            .release_profiles
            .values()
            .flat_map(|profile| &profile.companions)
        {
            if let Some(trust) = &pin.build_trust {
                trust.validate()?;
                for key in &self.trust_keys {
                    trust.check_publisher_key(key)?;
                }
            }
        }
        Ok(())
    }

    fn next_sequence(&self) -> Result<NonZeroU64> {
        self.sequence
            .checked_add(1)
            .and_then(NonZeroU64::new)
            .context("publisher catalog sequence exhausted")
    }
}

/// A signed catalog record for one package version. Besides the manifest
/// digest it carries what the resolver reads, so planning needs no manifests.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CatalogEntry(Arc<EntryData>);

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct EntryData {
    manifest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    architecture: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    summary: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    depends: Vec<Dependency>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    provides: BTreeMap<String, Option<Version>>,
}

impl Serialize for CatalogEntry {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for CatalogEntry {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        EntryData::deserialize(deserializer).map(|data| Self(Arc::new(data)))
    }
}

impl CatalogEntry {
    fn new(sha256: String, manifest: &Manifest) -> Self {
        Self(Arc::new(EntryData {
            manifest: sha256,
            architecture: manifest.architecture.clone(),
            summary: manifest.summary.clone(),
            depends: manifest.dependency.clone(),
            provides: manifest.provides.clone(),
        }))
    }

    pub(crate) fn manifest_digest(&self) -> &str {
        &self.0.manifest
    }

    fn architecture(&self) -> Option<&str> {
        self.0.architecture.as_deref()
    }

    pub(crate) fn summary(&self) -> Option<&str> {
        self.0.summary.as_deref()
    }

    pub(crate) fn dependencies(&self) -> &[Dependency] {
        &self.0.depends
    }

    pub(crate) fn provides(&self) -> &BTreeMap<String, Option<Version>> {
        &self.0.provides
    }

    pub(crate) fn supports_architecture(&self, architecture: &str) -> bool {
        self.architecture()
            .is_none_or(|target| target == architecture)
    }

    fn validate(&self) -> Result<()> {
        validate_digest(self.manifest_digest())?;
        if let Some(architecture) = self.architecture() {
            validate_publisher(architecture).context("invalid catalog package architecture")?;
        }
        if let Some(summary) = self.summary() {
            validate_summary(summary)?;
        }
        Ok(())
    }

    #[cfg(test)]
    fn digest_only(sha256: String) -> Self {
        Self(Arc::new(EntryData {
            manifest: sha256,
            architecture: None,
            summary: None,
            depends: Vec::new(),
            provides: BTreeMap::new(),
        }))
    }

    /// Bind the signed summary to the manifest it describes.
    fn check_manifest(&self, manifest: &Manifest) -> Result<()> {
        ensure!(
            self.architecture() == manifest.architecture.as_deref(),
            "catalog architecture differs from the manifest for {}",
            manifest.id()
        );
        ensure!(
            self.summary() == manifest.summary.as_deref(),
            "catalog summary differs from the manifest for {}",
            manifest.id()
        );
        ensure!(
            self.0.depends == manifest.dependency && self.0.provides == manifest.provides,
            "catalog dependency summary differs from the manifest for {}",
            manifest.id()
        );
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Withdrawal {
    manifest: CatalogEntry,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    attestation: Option<String>,
    /// The catalog sequence that first withdrew the package.
    sequence: u64,
}

/// What remains of a withdrawal after a signed pruning: the manifest binding,
/// so the ID cannot be reused and installed copies still verify.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Retired {
    manifest: String,
    withdrawn: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Published {
    pub sha256: String,
    pub manifest: Manifest,
    document: String,
}

impl Published {
    pub(crate) fn document(&self) -> &str {
        &self.document
    }

    /// Reconstruct a stored `Published` record from its canonical KDL document
    /// and recorded digest, without parsing JSON.
    pub(crate) fn from_stored(sha256: String, document: String) -> Result<Self> {
        let manifest = parse_manifest(&document)?;
        Ok(Self {
            sha256,
            manifest,
            document,
        })
    }

    pub(crate) fn verify(&self) -> Result<()> {
        self.manifest.validate(true)?;
        ensure!(
            parse_manifest(&self.document)? == self.manifest,
            "stored manifest does not match its KDL document"
        );
        ensure!(
            digest(self.document.as_bytes()) == self.sha256,
            "installed manifest digest mismatch for {}",
            self.manifest.id()
        );
        Ok(())
    }
}

fn load_manifest(repo: &Path, sha256: String) -> Result<Published> {
    let bytes = read_object(repo, "manifests", &sha256, MANIFEST_LIMIT)?;
    let document = String::from_utf8(bytes)?;
    let manifest = parse_manifest(&document)?;
    manifest.validate(true)?;
    Ok(Published {
        sha256,
        manifest,
        document,
    })
}

pub(crate) struct Snapshot {
    pub packages: Vec<Published>,
    pub(crate) builds: BuildEvidence,
    pub(crate) obsoletions: BTreeMap<String, Version>,
    pub(crate) rename_targets: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CatalogCheckpoint {
    pub(crate) catalog: String,
    #[serde(default, skip_serializing_if = "Track::is_rolling")]
    pub(crate) track: Track,
    sequence: u64,
    /// The trust root history of the catalog: the highest verified version.
    trust: TrustChain,
}

impl CatalogCheckpoint {
    pub(crate) fn sequence(&self) -> u64 {
        self.sequence
    }

    /// A client's pinned trust root after it accepts this checkpoint's
    /// catalog: the pinned history through the catalog's newest version.
    pub(crate) fn advance_pin(&self, pinned: &[u8]) -> Result<Vec<u8>> {
        trust::advance(pinned, &self.trust)
    }

    pub(crate) fn read_archive(
        &self,
        bytes: &[u8],
        publisher: &str,
        key: &[u8],
    ) -> Result<Catalog> {
        let catalog = decode_archived_catalog(bytes, &self.catalog, publisher, key)?;
        ensure!(
            self.track == catalog.track
                && self.sequence == catalog.sequence
                && self.trust == catalog.trust,
            "catalog checkpoint metadata mismatch"
        );
        Ok(catalog)
    }

    /// Check that a client whose publisher follows `following` may accept
    /// this catalog after `previous`, its last accepted one. Within a track
    /// the catalog must move forward. A client moves to another track only
    /// after the publisher's configured track changes (`cps publisher
    /// set-track`), and then only the trust root history must continue:
    /// each track keeps its own sequence.
    pub(crate) fn check_follows(&self, previous: Option<&Self>, following: &Track) -> Result<()> {
        ensure!(
            self.track == *following,
            "catalog {} belongs to track {}, but the publisher follows track {following}; switch tracks with `cps publisher set-track`",
            self.catalog,
            self.track
        );
        let Some(previous) = previous else {
            return Ok(());
        };
        if previous.catalog == self.catalog {
            ensure!(previous == self, "catalog checkpoint metadata mismatch");
            return Ok(());
        }
        if previous.track == self.track {
            check_catalog_sequence(previous.sequence, self.sequence)?;
        }
        previous.trust.check_successor(&self.trust)
    }
}

fn check_catalog_sequence(previous: u64, next: u64) -> Result<()> {
    ensure!(
        next > previous,
        "publisher catalog rollback or fork after sequence {previous}"
    );
    Ok(())
}

const PUBLIC_KEY_DER_LIMIT: u64 = 16 * 1024;
const SIGNING_KEY_DER_LIMIT: u64 = 16 * 1024;

fn read_key_der(path: &Path) -> Result<Vec<u8>> {
    (|| read_limited(File::open(path)?, PUBLIC_KEY_DER_LIMIT))()
        .with_context(|| format!("reading public key {}", path.display()))
}

/// Read an Ed25519 or ML-DSA-65 public key from a DER file, such as a builder key.
pub(crate) fn read_key(path: &Path) -> Result<PublicKey> {
    parse_public_key(&read_key_der(path)?)
        .with_context(|| format!("reading public key {}", path.display()))
}

/// Read a publisher's pinned trust root file. Its signatures are checked
/// against its own root keys and its canonical bytes are returned.
pub(crate) fn read_trust_root(path: &Path) -> Result<Vec<u8>> {
    trust::read_pinned(path)
}

/// Every key a pinned trust root names, for checks that builder keys differ.
pub(crate) fn trust_root_keys(pinned: &[u8]) -> Result<Vec<PublicKey>> {
    Ok(trust::pinned_keys(pinned)?.into_iter().collect())
}

/// The publisher that a pinned trust root, already read with
/// [`read_trust_root`], belongs to.
pub(crate) fn trust_root_publisher(pinned: &[u8]) -> Result<String> {
    Ok(trust::pinned_root(pinned)?.publisher)
}

/// The SHA-256 of the version 1 trust root of a pinned publisher: its
/// identity, which every later version names.
pub(crate) fn trust_root_genesis(pinned: &[u8]) -> Result<String> {
    trust::pinned_genesis(pinned)
}

/// Require `next` to be the pinned trust root `previous` or one advanced
/// from it along the same history.
pub(crate) fn check_trust_pin_advanced(previous: &[u8], next: &[u8]) -> Result<()> {
    trust::check_advanced(previous, next)
}

/// Whether two pinned trust roots belong to the same publisher identity.
pub(crate) fn same_trust_root(a: &[u8], b: &[u8]) -> Result<bool> {
    Ok(trust_root_genesis(a)? == trust_root_genesis(b)?)
}

/// The publisher that a pinned trust root file names.
pub(crate) fn pinned_publisher(path: &Path) -> Result<String> {
    trust_root_publisher(&read_trust_root(path)?)
        .with_context(|| format!("reading the publisher of {}", path.display()))
}

/// The publisher whose trust root a publication repository holds.
pub(crate) fn repository_publisher(repo: &Path) -> Result<String> {
    let store = trust::Store::read(repo)?
        .with_context(|| format!("repository {} has no trust root", repo.display()))?;
    Ok(store.verified.current().publisher.clone())
}

fn parse_public_key(bytes: &[u8]) -> Result<PublicKey> {
    // SubjectPublicKeyInfo for Ed25519 or ML-DSA-65, as emitted by
    // `openssl pkey -pubout -outform DER`.
    if let Some(key) = bytes.strip_prefix(ED25519_SPKI_PREFIX) {
        ensure!(
            key.len() == ED25519_PUBLIC_KEY_LEN,
            "invalid Ed25519 public key length"
        );
        return PublicKey::from_raw(key);
    }
    if let Some(key) = bytes.strip_prefix(ML_DSA_65_SPKI_PREFIX) {
        ensure!(
            key.len() == ML_DSA_65_PUBLIC_KEY_LEN,
            "invalid ML-DSA-65 public key length"
        );
        return PublicKey::from_raw(key);
    }
    anyhow::bail!("expected an Ed25519 or ML-DSA-65 DER public key")
}

/// The PKCS#8 v1 prefix of an Ed25519 private key, as OpenSSL writes it; the
/// 32-byte seed follows.
const PKCS8_V1: &[u8] = b"\x30\x2e\x02\x01\x00\x30\x05\x06\x03\x2b\x65\x70\x04\x22\x04\x20";
/// The PKCS#8 v2 prefix of an Ed25519 private key, as RFC 8410 and earlier CPS
/// builds write it; the seed follows, then [`PKCS8_V2_PUBLIC`] and the 32-byte
/// public key.
const PKCS8_V2: &[u8] = b"\x30\x51\x02\x01\x01\x30\x05\x06\x03\x2b\x65\x70\x04\x22\x04\x20";
const PKCS8_V2_PUBLIC: &[u8] = b"\x81\x21\x00";

/// Read an Ed25519 or ML-DSA-65 private key in DER PKCS#8.
///
/// Ed25519 keys are parsed in their exact v1 and v2 layouts so which keys load
/// does not depend on the crypto library. ML-DSA-65 keys accept RFC 9881
/// PKCS#8 encodings (seed, expanded, or both, checked for consistency).
pub(crate) fn read_signing_key(path: &Path) -> Result<SigningKey> {
    let bytes = read_limited(File::open(path)?, SIGNING_KEY_DER_LIMIT)
        .with_context(|| format!("reading signing key {}", path.display()))?;
    parse_signing_key(&bytes).with_context(|| format!("reading signing key {}", path.display()))
}

pub(crate) fn parse_signing_key(bytes: &[u8]) -> Result<SigningKey> {
    let invalid = || anyhow::anyhow!("expected an Ed25519 or ML-DSA-65 PKCS#8 private key in DER");
    if let Some(seed) = bytes.strip_prefix(PKCS8_V1) {
        ensure!(seed.len() == 32, invalid());
        return Ed25519KeyPair::from_seed_unchecked(seed)
            .map(SigningKey::from)
            .map_err(|_| invalid());
    }
    if let Some(rest) = bytes.strip_prefix(PKCS8_V2) {
        let (seed, rest) = rest.split_at_checked(32).ok_or_else(invalid)?;
        let public = rest.strip_prefix(PKCS8_V2_PUBLIC).ok_or_else(invalid)?;
        ensure!(public.len() == 32, invalid());
        return Ed25519KeyPair::from_seed_and_public_key(seed, public)
            .map(SigningKey::from)
            .map_err(|_| anyhow::anyhow!("the Ed25519 public key does not match the seed"));
    }
    ensure!(has_exact_der_sequence_len(bytes), invalid());
    PqdsaKeyPair::from_pkcs8(&ML_DSA_65_SIGNING, bytes)
        .map(SigningKey::from)
        .map_err(|_| invalid())
}

/// Check that `bytes` consists of a single DER SEQUENCE with no trailing bytes.
fn has_exact_der_sequence_len(bytes: &[u8]) -> bool {
    let Some((&0x30, rest)) = bytes.split_first() else {
        return false;
    };
    let Some((&tag, tail)) = rest.split_first() else {
        return false;
    };
    let (body_len, body) = match tag {
        0x00..=0x7f => (usize::from(tag), tail),
        0x81 => match tail.split_first() {
            Some((&len, body)) if len >= 0x80 => (usize::from(len), body),
            _ => return false,
        },
        0x82 => match tail.split_first_chunk::<2>() {
            Some((&[hi, lo], body)) => {
                let len = usize::from(u16::from_be_bytes([hi, lo]));
                if len < 0x100 {
                    return false;
                }
                (len, body)
            }
            None => return false,
        },
        _ => return false,
    };
    body.len() == body_len
}

/// A new ML-DSA-65 private key in DER PKCS#8 version 1 (seed form).
pub(crate) fn generate_signing_key() -> Result<Vec<u8>> {
    let key = PqdsaKeyPair::generate(&ML_DSA_65_SIGNING)
        .map_err(|_| anyhow::anyhow!("generating an ML-DSA-65 key"))?;
    let document = key
        .to_pkcs8v1()
        .map_err(|_| anyhow::anyhow!("encoding an ML-DSA-65 key"))?;
    Ok(document.as_ref().to_vec())
}

/// A new Ed25519 private key in DER PKCS#8 version 1, for TUF mirror roles.
pub(crate) fn generate_ed25519_signing_key() -> Result<Vec<u8>> {
    let mut seed = [0; 32];
    aws_lc_rs::rand::SecureRandom::fill(&aws_lc_rs::rand::SystemRandom::new(), &mut seed)
        .map_err(|_| anyhow::anyhow!("generating an Ed25519 key"))?;
    Ok([PKCS8_V1, &seed].concat())
}

pub(super) fn exact_publisher(id: &str) -> Result<&str> {
    let spec = PackageSpec::parse(id)?;
    spec.publisher
        .filter(|_| spec.version.is_some())
        .context("expected a full package ID with publisher and version")
}

pub(crate) fn read_current(repo: &Path) -> Result<String> {
    read_pointer(repo, "current")
}

fn read_pointer(repo: &Path, name: &str) -> Result<String> {
    let pointer = String::from_utf8(
        read_limited(Root::open(repo)?.file(name)?, 65)
            .with_context(|| format!("reading repository pointer {name}"))?,
    )?;
    parse_current(&pointer)
}

fn parse_current(pointer: &str) -> Result<String> {
    let hash = pointer.trim_end();
    validate_digest(hash)?;
    Ok(hash.to_owned())
}

pub(crate) fn read_limited(file: File, limit: u64) -> Result<Vec<u8>> {
    ensure!(
        file.metadata()?.len() <= limit,
        "repository file exceeds {limit} bytes"
    );
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= limit,
        "repository file exceeds {limit} bytes"
    );
    Ok(bytes)
}

fn read_object(repo: &Path, kind: &str, hash: &str, limit: u64) -> Result<Vec<u8>> {
    read_object_from(&crate::io_util::RepoDir::open(repo)?, kind, hash, limit)
}

pub(super) fn read_object_from(
    dir: &crate::io_util::RepoDir,
    kind: &str,
    hash: &str,
    limit: u64,
) -> Result<Vec<u8>> {
    validate_digest(hash)?;
    let object = format!("{kind}/{hash}");
    let bytes = read_limited(dir.file(&object)?, limit)
        .with_context(|| format!("reading repository object {object}"))?;
    ensure!(
        digest(&bytes) == hash,
        "digest mismatch for repository object {object}"
    );
    Ok(bytes)
}

pub(super) fn read_package_from(
    dir: &crate::io_util::RepoDir,
    publisher: &str,
    id: &str,
    entry: &CatalogEntry,
) -> Result<Published> {
    let sha256 = entry.manifest_digest().to_owned();
    let bytes = read_object_from(dir, "manifests", &sha256, MANIFEST_LIMIT)?;
    let document = String::from_utf8(bytes)?;
    let manifest = parse_manifest(&document)?;
    manifest.validate(true)?;
    ensure!(
        manifest.id() == id && manifest.publisher == publisher,
        "manifest identity mismatch for {id}"
    );
    entry.check_manifest(&manifest)?;
    Ok(Published {
        sha256,
        manifest,
        document,
    })
}

/// Read a catalog the client already pins, or a historical one. `key` is
/// the client's pinned trust root.
fn write_atomic(path: &Path, bytes: &[u8], immutable: bool) -> Result<()> {
    let parent = path.parent().context("missing object parent")?;
    if immutable && path.try_exists()? {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .context("invalid object name")?;
        ensure!(
            read_limited(Root::open(parent)?.file(name)?, bytes.len() as u64)? == bytes,
            "immutable object differs at {}",
            path.display()
        );
        return Ok(());
    }
    let mut file = NamedTempFile::new_in(parent)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    if immutable {
        file.persist_noclobber(path)?;
    } else {
        file.persist(path)?;
    }
    File::open(parent)?.sync_all()?;
    Ok(())
}

/// Store a content-addressed publication object. Objects are written without
/// a per-object fsync: [`Batch`] makes a publication's objects durable
/// at once, before the signed root that references them.
fn store(repo: &Path, kind: &str, bytes: &[u8]) -> Result<String> {
    let hash = digest(bytes);
    let parent = repo.join(kind);
    if parent.join(&hash).try_exists()? {
        let existing = Root::open(&parent)
            .and_then(|parent| parent.file(&hash))
            .and_then(|file| read_limited(file, bytes.len() as u64));
        if existing.is_ok_and(|existing| existing == bytes) {
            return Ok(hash);
        }
        // An object that does not match its digest name is damaged, for
        // example by a crash before a sync. These bytes are the correct ones.
    }
    let mut file = NamedTempFile::new_in(&parent)?;
    file.write_all(bytes)?;
    file.persist(parent.join(&hash))?;
    Ok(hash)
}

/// The filesystem that holds a directory, to make every object of a batch
/// durable with one sync instead of an fsync per object.
///
/// Open it before writing the batch. The kernel reports a failed write once to
/// each descriptor, and one opened later misses a failure that another program
/// has already been told about.
struct Batch(File);

impl Batch {
    fn new(directory: &Path) -> Result<Self> {
        Ok(Self(File::open(directory)?))
    }

    fn sync(&self) -> Result<()> {
        rustix::fs::syncfs(&self.0).context("flushing written objects to disk")
    }
}

fn lock_repo(repo: &Path) -> Result<File> {
    fs::create_dir_all(repo)?;
    Root::open(repo)?;
    lock_file(&repo.join("publish.lock"))
}

fn lock_file(path: &Path) -> Result<File> {
    let lock = File::from(open(
        path,
        OFlags::CREATE | OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?);
    ensure!(lock.metadata()?.is_file(), "invalid repository lock");
    flock(&lock, FlockOperation::LockExclusive)?;
    Ok(lock)
}

fn path_present(path: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

fn prepare_objects(repo: &Path) -> Result<()> {
    let root = Root::open(repo)?;
    for dir in [
        "catalogs",
        SHARD_OBJECTS,
        "manifests",
        "blobs",
        "attestations",
        FILE_INDEX_OBJECTS,
        rebuild::OBJECTS,
    ] {
        if !path_present(&repo.join(dir))? {
            fs::create_dir(repo.join(dir))?;
        }
        root.dir(dir)?;
    }
    File::open(repo)?.sync_all()?;
    Ok(())
}

fn lock_trust(repo: &Path) -> Result<(File, Option<trust::Store>)> {
    let lock = lock_repo(repo)?;
    Ok((lock, trust::Store::read(repo)?))
}

/// Create a repository's first trust root with one key as its only root key
/// and its only catalog key: a 1-of-1 setup. Returns the trust root's path.
pub(crate) fn init_trust(
    repo: &Path,
    publisher: &str,
    key: &Path,
    expires: Option<&str>,
) -> Result<PathBuf> {
    validate_publisher(publisher)?;
    let signers = Signers::open(key)?;
    let keys: BTreeSet<_> = signers.public_keys().into_iter().map(trust::Key).collect();
    let (_lock, store) = lock_trust(repo)?;
    ensure!(
        store.is_none(),
        "repository {} already has a trust root",
        repo.display()
    );
    let root = trust::draft_with(
        None,
        Some(publisher),
        Some(keys.clone()),
        None,
        Some(keys),
        None,
        expires,
    )?;
    let signed = trust::combine(None, &root.encode()?, Vec::new(), Some(&signers))?;
    trust::store(repo, &signed)
}

/// The unsigned payload of the repository's next trust root version.
pub(crate) fn draft_trust(repo: &Path, change: &TrustDraft<'_>) -> Result<Vec<u8>> {
    let store = trust::Store::read(repo)?;
    trust::draft(store.as_ref().map(|store| store.verified.current()), change)?.encode()
}

/// Detached signatures over a trust root draft, one JSON object per line.
pub(crate) fn sign_trust(draft: &Path, keys: &(impl KeySpecs + ?Sized)) -> Result<Vec<u8>> {
    trust::sign_detached(&trust::read_draft(draft)?, &Signers::open(keys)?)
}

/// Combine a draft with detached signatures and signing keys, verify it as
/// the repository's next trust root version, and store it.
pub(crate) fn commit_trust(
    repo: &Path,
    draft: &Path,
    signatures: &[PathBuf],
    keys: &[PathBuf],
) -> Result<PathBuf> {
    let payload = trust::read_draft(draft)?;
    let detached = signatures
        .iter()
        .map(|path| trust::read_detached(path))
        .collect::<Result<Vec<_>>>()?
        .concat();
    let signers = (!keys.is_empty())
        .then(|| Signers::open(keys))
        .transpose()?;
    let (_lock, store) = lock_trust(repo)?;
    let signed = trust::combine(
        store.as_ref().map(|store| store.verified.current()),
        &payload,
        detached,
        signers.as_ref(),
    )?;
    trust::store(repo, &signed)
}

/// Draft, sign, and store the next trust root version in one step.
pub(crate) fn rotate_trust(
    repo: &Path,
    change: &TrustDraft<'_>,
    keys: &(impl KeySpecs + ?Sized),
) -> Result<PathBuf> {
    let signers = Signers::open(keys)?;
    let (_lock, store) = lock_trust(repo)?;
    let store = store.with_context(|| {
        format!(
            "repository {} has no trust root; create one with `cps repo trust init`",
            repo.display()
        )
    })?;
    let previous = store.verified.current();
    let payload = trust::draft(Some(previous), change)?.encode()?;
    let signed = trust::combine(Some(previous), &payload, Vec::new(), Some(&signers))?;
    trust::store(repo, &signed)
}

/// The path of a stored trust root version in a repository.
pub(crate) fn trust_root_path(repo: &Path, version: u64) -> PathBuf {
    trust::Store::path(repo, version)
}

/// Describe a trust root file, or a repository's newest trust root version.
pub(crate) fn show_trust(path: &Path) -> Result<String> {
    trust::describe(path)
}

pub(crate) fn list_withdrawals(
    repo: &Path,
    publisher: &str,
    key: &Path,
) -> Result<BTreeMap<String, String>> {
    let (catalog, _) = read_current_catalog(repo, publisher, &read_trust_root(key)?)?;
    Ok(catalog
        .withdrawals
        .into_iter()
        .map(|(id, withdrawal)| (id, withdrawal.manifest.manifest_digest().to_owned()))
        .collect())
}

type FileIndex = BTreeMap<String, BTreeSet<String>>;

fn index_shard(repo: &Path, previous: Option<&Shard>, shard: &Shard) -> Result<Option<String>> {
    let reusable = previous.and_then(|previous| {
        let index = previous.file_index.as_ref()?;
        Some((previous, index))
    });
    let (mut index, known) = match reusable {
        Some((previous, hash)) if previous.entries == shard.entries => {
            return Ok(Some(hash.clone()));
        }
        Some((previous, hash)) => {
            let mut index = read_file_index(repo, hash)?;
            index.retain(|_, ids| {
                ids.retain(|id| {
                    shard.entries.get(id) == previous.entries.get(id)
                        && shard.entries.contains_key(id)
                });
                !ids.is_empty()
            });
            (index, Some(&previous.entries))
        }
        None => (FileIndex::new(), None),
    };
    for (id, entry) in &shard.entries {
        if known.is_some_and(|known| known.get(id) == Some(entry)) {
            continue;
        }
        let package = read_package(repo, &shard.publisher, id, entry)?;
        for action in &package.manifest.action {
            let path = action.path();
            let basename = path.rsplit('/').next().unwrap_or(path);
            index
                .entry(basename.to_owned())
                .or_default()
                .insert(id.clone());
        }
    }
    let bytes = serde_json::to_vec(&FileIndexDocument {
        format: FILE_INDEX_FORMAT,
        entries: index,
    })?;
    ensure!(
        bytes.len() as u64 <= FILE_INDEX_LIMIT,
        "file index exceeds {FILE_INDEX_LIMIT} bytes"
    );
    Ok(Some(store(repo, FILE_INDEX_OBJECTS, &bytes)?))
}

/// Sign and publish `catalog` as an ordinary publication.
const FILE_INDEX_FORMAT: u32 = 1;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct FileIndexDocument {
    format: u32,
    entries: FileIndex,
}

pub(crate) fn read_file_index(repo: &Path, hash: &str) -> Result<FileIndex> {
    let bytes = read_object(repo, FILE_INDEX_OBJECTS, hash, FILE_INDEX_LIMIT)?;
    let document: FileIndexDocument = serde_json::from_slice(&bytes)?;
    ensure!(
        document.format == FILE_INDEX_FORMAT,
        "unsupported file index format {}",
        document.format
    );
    Ok(document.entries)
}

/// The package IDs whose manifests have a file with this basename,
/// according to the signed per-shard file indexes.
pub(crate) fn search_file_index(
    repo: &Path,
    indexes: &[String],
    basename: &str,
) -> Result<BTreeSet<String>> {
    let mut found = BTreeSet::new();
    for hash in indexes {
        if let Some(ids) = read_file_index(repo, hash)?.remove(basename) {
            found.extend(ids);
        }
    }
    Ok(found)
}

#[cfg(test)]
pub(crate) fn stage_blob(repo: &Path, node: &Node, destination: &mut File) -> Result<()> {
    release::pack_cache::PayloadStore::open(repo)?.stage_one(node, destination)
}

pub(crate) fn stage_blob_from(
    dir: &crate::io_util::RepoDir,
    node: &Node,
    destination: &mut File,
) -> Result<()> {
    let Node::File { sha256, .. } = node else {
        anyhow::bail!("expected a file payload");
    };
    validate_digest(sha256)?;
    let source = dir
        .file(&format!("blobs/{sha256}"))
        .with_context(|| format!("opening repository payload {sha256}"))?;
    copy_payload(&source, node, destination)
}

pub(crate) fn canonical_repo(repo: &Path) -> Result<PathBuf> {
    fs::canonicalize(repo).with_context(|| format!("opening repository {}", repo.display()))
}

#[cfg(test)]
pub(crate) use tests::sign_profile_with_missing_dependency;

#[cfg(test)]
mod tests;
