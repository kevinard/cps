use std::{collections::BTreeMap, path::Path};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use super::{
    CatalogCheckpoint, CatalogPin, PublicKey, Published,
    keys::trust::{self, Freshness},
    read_current_catalog, read_object, read_selected_catalog, read_trust_root,
};
use crate::{
    attestation::{ATTESTATION_LIMIT, BuildTrust},
    model::{FileDigest, digest, validate_digest},
};

pub(crate) struct BuildEvidence {
    pub(super) attestations: BTreeMap<String, String>,
    pub(super) publisher_keys: Vec<PublicKey>,
    pub(crate) history: CatalogCheckpoint,
}

/// Local record of an authenticated catalog's admission of a manifest.
/// The envelope and publisher trust root history are independently verifiable.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BuildReceipt {
    pub publisher: String,
    pub manifest: String,
    attestation: String,
    history: CatalogCheckpoint,
}

impl BuildReceipt {
    fn new(package: &Published, attestation: &str, history: &CatalogCheckpoint) -> Self {
        Self {
            publisher: package.manifest.publisher.clone(),
            manifest: package.sha256.clone(),
            attestation: attestation.to_owned(),
            history: history.clone(),
        }
    }

    pub(crate) fn read_attestation(&self, repo: &Path) -> Result<Vec<u8>> {
        read_object(repo, "attestations", &self.attestation, ATTESTATION_LIMIT)
    }

    pub(crate) fn catalog(&self) -> &str {
        &self.history.catalog
    }

    pub(crate) fn attestation(&self) -> &str {
        &self.attestation
    }

    pub(crate) fn check_attestation(&self, expected: &str) -> Result<()> {
        ensure!(
            self.attestation == expected,
            "archived build attestation differs from the signed catalog"
        );
        Ok(())
    }

    pub(crate) fn verify(
        &self,
        bytes: &[u8],
        package: &Published,
        anchor: &[u8],
        trust: &BuildTrust,
    ) -> Result<()> {
        validate_digest(&self.history.catalog)?;
        ensure!(
            self.manifest == package.sha256 && self.publisher == package.manifest.publisher,
            "archived build receipt belongs to a different package"
        );
        ensure!(
            digest(bytes) == self.attestation,
            "archived build attestation digest mismatch"
        );
        let history = trust::verify(
            &self.publisher,
            &self.history.trust,
            anchor,
            Freshness::Pinned,
        )?;
        for key in history.keys() {
            trust.check_publisher_key(&key)?;
        }
        package.verify()?;
        verify_package_attestation(bytes, trust, package)
    }
}

impl BuildEvidence {
    pub(crate) fn check_receipt(&self, package: &Published, receipt: &BuildReceipt) -> Result<()> {
        let id = package.manifest.id();
        let expected = self
            .attestations
            .get(&id)
            .with_context(|| format!("no build attestation for {id}"))?;
        receipt.check_attestation(expected)
    }

    pub(crate) fn verify_policies(
        &self,
        repo: &Path,
        package: &Published,
        signed: Option<&BuildTrust>,
        local: Option<&BuildTrust>,
    ) -> Result<Option<BuildReceipt>> {
        let local = local.filter(|trust| Some(*trust) != signed);
        if signed.is_none() && local.is_none() {
            return Ok(None);
        }
        self.verify(repo, signed.into_iter().chain(local), package)
            .map(Some)
    }

    pub(crate) fn check_keys(&self, trust: &BuildTrust) -> Result<()> {
        for key in &self.publisher_keys {
            trust.check_publisher_key(key)?;
        }
        Ok(())
    }

    pub(crate) fn verify<'a>(
        &self,
        repo: &Path,
        policies: impl IntoIterator<Item = &'a BuildTrust>,
        package: &Published,
    ) -> Result<BuildReceipt> {
        let mut policies = policies.into_iter().peekable();
        ensure!(policies.peek().is_some(), "missing builder policy");
        let id = package.manifest.id();
        let hash = self
            .attestations
            .get(&id)
            .with_context(|| format!("no build attestation for {id}"))?;
        let bytes = read_object(repo, "attestations", hash, ATTESTATION_LIMIT)
            .with_context(|| format!("reading build attestation for {id}"))?;
        for trust in policies {
            self.check_keys(trust)?;
            verify_package_attestation(&bytes, trust, package)?;
        }
        Ok(BuildReceipt::new(package, hash, &self.history))
    }
}

fn verify_repository_attestation(
    repo: &Path,
    trust: &BuildTrust,
    package: &Published,
    hash: &str,
) -> Result<()> {
    let id = package.manifest.id();
    let bytes = read_object(repo, "attestations", hash, ATTESTATION_LIMIT)
        .with_context(|| format!("reading build attestation for {id}"))?;
    verify_package_attestation(&bytes, trust, package)
}

fn verify_package_attestation(bytes: &[u8], trust: &BuildTrust, package: &Published) -> Result<()> {
    trust
        .verify(
            bytes,
            &package.manifest,
            FileDigest {
                sha256: package.sha256.clone(),
                size: package.document.len() as u64,
            },
        )
        .with_context(|| format!("verifying build evidence for {}", package.manifest.id()))
}

#[derive(Default)]
pub(crate) struct BuildAudit {
    pub verified: usize,
    pub failures: Vec<String>,
    pub(crate) receipts: Vec<BuildReceipt>,
}

pub(crate) fn audit_installed_builds<'a>(
    repo: &Path,
    publisher: &str,
    key: &[u8],
    pin: Option<&CatalogPin>,
    check: impl FnOnce(&CatalogCheckpoint) -> Result<()>,
    trust: &BuildTrust,
    installed: impl IntoIterator<Item = &'a Published>,
) -> Result<BuildAudit> {
    let (catalog, hash) = read_selected_catalog(repo, publisher, key, pin)?;
    for key in catalog.publisher_keys() {
        trust.check_publisher_key(&key)?;
    }
    let mut audit = BuildAudit::default();
    let history = catalog.checkpoint(hash);
    check(&history)?;
    for package in installed {
        let id = package.manifest.id();
        let installed_record = || {
            package.verify()?;
            catalog
                .check_installed(package)?
                .with_context(|| format!("no build attestation for {id}"))
        };
        let result = installed_record()
            .with_context(|| format!("checking installed manifest for {id}"))
            .and_then(|attestation| {
                verify_repository_attestation(repo, trust, package, attestation)?;
                Ok(BuildReceipt::new(package, attestation, &history))
            });
        match result {
            Ok(receipt) => {
                audit.verified += 1;
                audit.receipts.push(receipt);
            }
            Err(error) => audit.failures.push(format!("{error:#}")),
        }
    }
    Ok(audit)
}

pub(crate) fn read_attestation(
    repo: &Path,
    publisher: &str,
    key: &Path,
    id: &str,
) -> Result<Vec<u8>> {
    let (catalog, _) = read_current_catalog(repo, publisher, &read_trust_root(key)?)?;
    let hash = catalog
        .package_record(id)
        .and_then(|(_, attestation)| attestation)
        .with_context(|| format!("no build attestation for {id}"))?;
    read_object(repo, "attestations", hash, ATTESTATION_LIMIT)
}
