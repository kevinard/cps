//! CSAF 2.0 VEX export for signed release profile advisories.

use std::{collections::BTreeMap, path::Path};

use anyhow::{Context, Result, ensure};
use jiff::Timestamp;
use serde_json::{Value, json};

use crate::repo::{
    AdvisorySeverity, AdvisoryStatus, Published, ReleaseAdvisory, ReleaseProfile,
    load_catalog_packages, read_trust_root, read_verified_catalog,
};

/// Build a canonical Package URL (PURL) for a CPS package.
pub(crate) fn package_purl(
    publisher: &str,
    name: &str,
    version: &str,
    architecture: Option<&str>,
) -> String {
    match architecture.filter(|arch| !arch.is_empty() && *arch != "any") {
        Some(arch) => format!("pkg:cps/{publisher}/{name}@{version}?arch={arch}"),
        None => format!("pkg:cps/{publisher}/{name}@{version}"),
    }
}

/// Deterministic RFC 3339 UTC timestamp honoring `SOURCE_DATE_EPOCH`.
pub(crate) fn deterministic_timestamp() -> Result<String> {
    let ts = match std::env::var("SOURCE_DATE_EPOCH") {
        Ok(raw) => {
            let secs: i64 = raw
                .trim()
                .parse()
                .with_context(|| format!("invalid SOURCE_DATE_EPOCH {raw:?}"))?;
            Timestamp::from_second(secs).context("SOURCE_DATE_EPOCH out of range")?
        }
        Err(std::env::VarError::NotPresent) => {
            Timestamp::from_second(crate::clock::now().as_second())
                .context("clock timestamp out of range")?
        }
        Err(err) => return Err(err).context("reading SOURCE_DATE_EPOCH"),
    };
    Ok(ts.to_string())
}

/// Export signed advisories for `profile_name` as a CSAF 2.0 `csaf_vex` JSON document.
pub(crate) fn export_profile_csaf(
    repo: &Path,
    publisher: &str,
    trust_root: &Path,
    profile_name: &str,
    catalog_hash: Option<&str>,
) -> Result<Value> {
    let key = read_trust_root(trust_root)?;
    let (mut catalog, hash) = read_verified_catalog(repo, publisher, &key, catalog_hash)?;
    let packages = load_catalog_packages(repo, &mut catalog)?;
    let profile = catalog
        .release_profile(profile_name)
        .with_context(|| format!("profile {profile_name:?} not found in catalog {hash}"))?;
    let generated_at = deterministic_timestamp()?;
    build_csaf_document(
        publisher,
        catalog.track().as_str(),
        catalog.sequence(),
        &hash,
        profile_name,
        profile,
        &packages,
        &generated_at,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_csaf_document(
    publisher: &str,
    track: &str,
    sequence: u64,
    catalog_hash: &str,
    profile_name: &str,
    profile: &ReleaseProfile,
    catalog_packages: &[Published],
    generated_at: &str,
) -> Result<Value> {
    let by_digest: BTreeMap<&str, &Published> = catalog_packages
        .iter()
        .map(|pkg| (pkg.sha256.as_str(), pkg))
        .collect();

    let mut product_ids: BTreeMap<(&str, &str), String> = BTreeMap::new();
    let mut full_product_names = Vec::new();

    for (name, digest) in &profile.composition {
        if let Some(pkg) = by_digest.get(digest.as_str()) {
            let manifest = &pkg.manifest;
            let version = manifest.version.to_string();
            let pid = format!("cps:{}:{name}@{version}", manifest.publisher);
            let purl = package_purl(
                &manifest.publisher,
                name,
                &version,
                manifest
                    .architecture
                    .as_deref()
                    .or(Some(profile.architecture.as_str())),
            );
            product_ids.insert((manifest.publisher.as_str(), name.as_str()), pid.clone());
            full_product_names.push(json!({
                "name": format!("cps://{}/{name}@{version}", manifest.publisher),
                "product_id": pid,
                "product_identification_helper": {
                    "purl": purl,
                    "hashes": [{
                        "filename": format!("{name}.manifest.kdl"),
                        "file_hashes": [{
                            "algorithm": "sha256",
                            "value": digest,
                        }]
                    }]
                }
            }));
        }
    }

    // Ensure companion-publisher packages referenced by advisories also have product entries.
    for advisory in &profile.advisories {
        let key = (advisory.publisher.as_str(), advisory.package.as_str());
        if let std::collections::btree_map::Entry::Vacant(entry) = product_ids.entry(key) {
            let version = advisory
                .fixed
                .as_ref()
                .map(ToString::to_string)
                .or_else(|| {
                    profile
                        .roots
                        .get(&advisory.package)
                        .map(ToString::to_string)
                })
                .unwrap_or_else(|| "unknown".to_owned());
            let pid = format!("cps:{}:{}@{version}", advisory.publisher, advisory.package);
            let purl = package_purl(
                &advisory.publisher,
                &advisory.package,
                &version,
                Some(profile.architecture.as_str()),
            );
            entry.insert(pid.clone());
            full_product_names.push(json!({
                "name": format!("cps://{}/{}@{version}", advisory.publisher, advisory.package),
                "product_id": pid,
                "product_identification_helper": {
                    "purl": purl,
                }
            }));
        }
    }

    let mut vulnerabilities = Vec::with_capacity(profile.advisories.len());
    for advisory in &profile.advisories {
        advisory.validate()?;
        let pid = product_ids
            .get(&(advisory.publisher.as_str(), advisory.package.as_str()))
            .cloned()
            .with_context(|| {
                format!(
                    "advisory {} references missing product {}/{}",
                    advisory.id, advisory.publisher, advisory.package
                )
            })?;
        vulnerabilities.push(csaf_vulnerability(advisory, &pid, generated_at));
    }

    let tracking_id = format!("cps-{publisher}-{track}-{profile_name}-{sequence}");
    ensure!(!tracking_id.is_empty(), "empty CSAF tracking identifier");

    Ok(json!({
        "document": {
            "category": "csaf_vex",
            "csaf_version": "2.0",
            "title": format!("CPS VEX advisories for {publisher}/{profile_name} (track {track}, catalog {sequence})"),
            "publisher": {
                "category": "vendor",
                "name": publisher,
                "namespace": format!("urn:cps:publisher:{publisher}"),
            },
            "tracking": {
                "id": tracking_id,
                "status": "final",
                "version": sequence.to_string(),
                "initial_release_date": generated_at,
                "current_release_date": generated_at,
                "generator": {
                    "engine": {
                        "name": env!("CARGO_PKG_NAME"),
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                    "date": generated_at,
                },
                "revision_history": [{
                    "date": generated_at,
                    "number": sequence.to_string(),
                    "summary": format!("Signed catalog {catalog_hash}"),
                }],
            },
            "notes": [{
                "category": "general",
                "title": "Signed Catalog Metadata",
                "text": format!(
                    "Generated from verified CPS catalog {catalog_hash} (publisher {publisher}, track {track}, profile {profile_name}, architecture {}).",
                    profile.architecture
                ),
            }],
        },
        "product_tree": {
            "full_product_names": full_product_names,
        },
        "vulnerabilities": vulnerabilities,
    }))
}

fn csaf_vulnerability(advisory: &ReleaseAdvisory, product_id: &str, fallback_date: &str) -> Value {
    let mut ids = vec![json!({
        "system_name": "CPS Advisory ID",
        "text": advisory.id,
    })];
    let mut primary_cve: Option<&str> = None;
    for alias in &advisory.cves {
        if primary_cve.is_none() && alias.starts_with("CVE-") {
            primary_cve = Some(alias.as_str());
        }
        let system = if alias.starts_with("CVE-") {
            "CVE"
        } else if alias.starts_with("GHSA-") {
            "GHSA"
        } else {
            "External"
        };
        ids.push(json!({
            "system_name": system,
            "text": alias,
        }));
    }

    let product_status = match advisory.status {
        AdvisoryStatus::Fixed => json!({ "fixed": [product_id] }),
        AdvisoryStatus::NotAffected => json!({ "known_not_affected": [product_id] }),
        AdvisoryStatus::UnderInvestigation => json!({ "under_investigation": [product_id] }),
    };

    let mut notes = vec![json!({
        "category": "description",
        "text": advisory.summary,
    })];
    if advisory.affected != "*" {
        notes.push(json!({
            "category": "details",
            "title": "Affected Version Range",
            "text": format!("cps://{}/{} {}", advisory.publisher, advisory.package, advisory.affected),
        }));
    }

    let mut obj = serde_json::Map::new();
    if let Some(cve) = primary_cve {
        obj.insert("cve".to_owned(), Value::String(cve.to_owned()));
    }
    obj.insert("ids".to_owned(), Value::Array(ids));
    obj.insert("title".to_owned(), Value::String(advisory.summary.clone()));
    obj.insert("notes".to_owned(), Value::Array(notes));
    obj.insert("product_status".to_owned(), product_status);
    obj.insert(
        "release_date".to_owned(),
        Value::String(
            advisory
                .published
                .clone()
                .unwrap_or_else(|| fallback_date.to_owned()),
        ),
    );

    if advisory.severity.is_some() || advisory.cvss.is_some() {
        let mut score = serde_json::Map::new();
        score.insert("products".to_owned(), json!([product_id]));
        if let Some(cvss) = &advisory.cvss {
            if cvss.starts_with("CVSS:3.1/") {
                score.insert(
                    "cvss_v3".to_owned(),
                    json!({
                        "version": "3.1",
                        "vectorString": cvss,
                        "baseSeverity": csaf_severity(advisory.severity),
                    }),
                );
            } else if cvss.starts_with("CVSS:3.0/") {
                score.insert(
                    "cvss_v3".to_owned(),
                    json!({
                        "version": "3.0",
                        "vectorString": cvss,
                        "baseSeverity": csaf_severity(advisory.severity),
                    }),
                );
            } else {
                // Non-CVSSv3 vector or numeric score: record in a threat note below.
                score.insert("cvss_raw".to_owned(), Value::String(cvss.clone()));
            }
        }
        if score.contains_key("cvss_v3") {
            obj.insert(
                "scores".to_owned(),
                Value::Array(vec![Value::Object(score)]),
            );
        } else if let Some(sev) = advisory.severity {
            obj.insert(
                "threats".to_owned(),
                json!([{
                    "category": "impact",
                    "details": match &advisory.cvss {
                        Some(cvss) => format!("severity={} ({cvss})", sev.as_str()),
                        None => format!("severity={}", sev.as_str()),
                    },
                    "product_ids": [product_id],
                }]),
            );
        }
    }

    if advisory.status == AdvisoryStatus::NotAffected
        && let Some(justification) = &advisory.justification
    {
        obj.insert(
            "flags".to_owned(),
            json!([{
                "label": justification,
                "product_ids": [product_id],
            }]),
        );
    }

    if let Some(action) = &advisory.action {
        obj.insert(
            "remediations".to_owned(),
            json!([{
                "category": "vendor_fix",
                "details": action,
                "product_ids": [product_id],
            }]),
        );
    }

    Value::Object(obj)
}

fn csaf_severity(severity: Option<AdvisorySeverity>) -> &'static str {
    match severity {
        Some(AdvisorySeverity::Low) => "LOW",
        Some(AdvisorySeverity::Medium) => "MEDIUM",
        Some(AdvisorySeverity::High) => "HIGH",
        Some(AdvisorySeverity::Critical) => "CRITICAL",
        None => "MEDIUM",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Version;

    #[test]
    fn purl_formats_architecture_consistently() {
        assert_eq!(
            package_purl("canopa", "library/openssl", "3.4.0-1", Some("x86_64")),
            "pkg:cps/canopa/library/openssl@3.4.0-1?arch=x86_64"
        );
        assert_eq!(
            package_purl("canopa", "system/ca-certificates", "2026-1", Some("any")),
            "pkg:cps/canopa/system/ca-certificates@2026-1"
        );
    }

    #[test]
    fn csaf_vex_maps_fixed_and_not_affected_advisories() -> Result<()> {
        let profile = ReleaseProfile {
            architecture: "x86_64".to_owned(),
            facets: BTreeMap::new(),
            variants: BTreeMap::new(),
            facet_overrides: Default::default(),
            companions: Vec::new(),
            roots: BTreeMap::from([("library/runtime".to_owned(), "2.0.0-0".parse::<Version>()?)]),
            composition: BTreeMap::new(),
            elf_library_dirs: Vec::new(),
            elf_symbol_versions: false,
            elf_require_declarations: false,
            rollout_percentage: None,
            advisories: vec![
                ReleaseAdvisory {
                    id: "CPS-2026-01".to_owned(),
                    package: "library/runtime".to_owned(),
                    publisher: "canopa".to_owned(),
                    status: AdvisoryStatus::Fixed,
                    affected: "<2.0.0-0".to_owned(),
                    fixed: Some("2.0.0-0".parse()?),
                    summary: "Heap overflow fix".to_owned(),
                    action: Some("Restart services".to_owned()),
                    cves: vec![
                        "CVE-2026-11111".to_owned(),
                        "GHSA-aaaa-bbbb-cccc".to_owned(),
                    ],
                    severity: Some(AdvisorySeverity::High),
                    cvss: Some("CVSS:3.1/AV:N/AC:L/PR:N/UI:N/S:U/C:H/I:H/A:H".to_owned()),
                    justification: None,
                    published: Some("2026-12-15T00:00:00Z".to_owned()),
                },
                ReleaseAdvisory {
                    id: "CPS-2026-02".to_owned(),
                    package: "library/runtime".to_owned(),
                    publisher: "canopa".to_owned(),
                    status: AdvisoryStatus::NotAffected,
                    affected: "*".to_owned(),
                    fixed: None,
                    summary: "Optional module not compiled".to_owned(),
                    action: None,
                    cves: vec!["CVE-2026-22222".to_owned()],
                    severity: Some(AdvisorySeverity::Medium),
                    cvss: None,
                    justification: Some("vulnerable_code_not_present".to_owned()),
                    published: Some("2026-12-15T12:00:00Z".to_owned()),
                },
            ],
        };

        let doc = build_csaf_document(
            "canopa",
            "2027",
            4,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "server",
            &profile,
            &[],
            "2026-12-16T00:00:00Z",
        )?;

        assert_eq!(doc["document"]["csaf_version"], "2.0");
        assert_eq!(doc["document"]["category"], "csaf_vex");
        let vulns = doc["vulnerabilities"].as_array().unwrap();
        assert_eq!(vulns.len(), 2);
        assert_eq!(vulns[0]["cve"], "CVE-2026-11111");
        assert_eq!(
            vulns[0]["product_status"]["fixed"][0],
            "cps:canopa:library/runtime@2.0.0-0"
        );
        assert_eq!(vulns[0]["remediations"][0]["details"], "Restart services");
        assert_eq!(vulns[0]["scores"][0]["cvss_v3"]["baseSeverity"], "HIGH");

        assert_eq!(vulns[1]["cve"], "CVE-2026-22222");
        assert_eq!(
            vulns[1]["product_status"]["known_not_affected"][0],
            "cps:canopa:library/runtime@2.0.0-0"
        );
        assert_eq!(vulns[1]["flags"][0]["label"], "vulnerable_code_not_present");
        Ok(())
    }
}
