//! CSAF 2.0 VEX export for signed release profile advisories, plus shared
//! PURL, deterministic timestamp, and companion-catalog helpers for SBOM/CSAF.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    str::FromStr,
};

use anyhow::{Context, Result, ensure};
use jiff::Timestamp;
use serde_json::{Value, json};

use crate::repo::{
    AdvisoryStatus, Catalog, Published, ReleaseAdvisory, ReleaseProfile, load_catalog_packages,
    pinned_publisher, read_trust_root, read_verified_catalog,
};

/// Companion repository and pinned trust root passed as `REPO:TRUST_ROOT`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CompanionRepo {
    pub repo: PathBuf,
    pub trust_root: PathBuf,
}

impl FromStr for CompanionRepo {
    type Err = anyhow::Error;

    fn from_str(raw: &str) -> Result<Self> {
        let (repo, trust_root) = raw.rsplit_once(':').context(
            "expected REPO:TRUST_ROOT (for example /srv/cps/extras:/etc/cps/extras.trust.json)",
        )?;
        ensure!(
            !repo.is_empty(),
            "missing companion repository path before ':'"
        );
        ensure!(
            !trust_root.is_empty(),
            "missing companion trust root path after ':'"
        );
        Ok(Self {
            repo: PathBuf::from(repo),
            trust_root: PathBuf::from(trust_root),
        })
    }
}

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

/// Load every package manifest referenced by `profile.composition`, verifying
/// any pinned companion catalogs supplied in `companions`. Fails explicitly if
/// any package digest in the composition cannot be resolved.
pub(crate) fn load_profile_packages(
    repo: &Path,
    catalog: &mut Catalog,
    profile_name: &str,
    profile: &ReleaseProfile,
    companions: &[CompanionRepo],
) -> Result<Vec<Published>> {
    let mut by_digest: BTreeMap<String, Published> = load_catalog_packages(repo, catalog)?
        .into_iter()
        .map(|pkg| (pkg.sha256.clone(), pkg))
        .collect();

    let mut companion_map: BTreeMap<String, &CompanionRepo> = BTreeMap::new();
    for companion in companions {
        let publisher = pinned_publisher(&companion.trust_root)?;
        ensure!(
            companion_map.insert(publisher.clone(), companion).is_none(),
            "duplicate --companion repository for publisher {publisher}"
        );
    }

    let mut missing_companions = BTreeSet::new();
    for pin in &profile.companions {
        if let Some(companion) = companion_map.get(&pin.publisher) {
            let key = read_trust_root(&companion.trust_root)?;
            let (mut comp_catalog, _) =
                read_verified_catalog(&companion.repo, &pin.publisher, &key, Some(&pin.sha256))
                    .with_context(|| {
                        format!(
                            "loading pinned companion catalog {} ({}) for profile {profile_name}",
                            pin.publisher, pin.sha256
                        )
                    })?;
            for pkg in load_catalog_packages(&companion.repo, &mut comp_catalog)? {
                by_digest.entry(pkg.sha256.clone()).or_insert(pkg);
            }
        } else {
            missing_companions.insert(pin.publisher.as_str());
        }
    }

    let mut resolved = Vec::with_capacity(profile.composition.len());
    let mut unresolved = Vec::new();
    for (name, digest) in &profile.composition {
        if let Some(pkg) = by_digest.get(digest) {
            resolved.push(pkg.clone());
        } else {
            unresolved.push(format!("{name} ({digest})"));
        }
    }
    if !unresolved.is_empty() {
        if missing_companions.is_empty() {
            anyhow::bail!(
                "profile {profile_name:?} references package manifests absent from the verified catalogs: {}",
                unresolved.join(", ")
            );
        }
        let needed: Vec<&str> = missing_companions.into_iter().collect();
        anyhow::bail!(
            "profile {profile_name:?} includes companion packages that could not be resolved ({}); pass --companion REPO:TRUST_ROOT for: {}",
            unresolved.join(", "),
            needed.join(", ")
        );
    }
    Ok(resolved)
}

/// Export signed advisories for `profile_name` as a CSAF 2.0 `csaf_vex` JSON document.
pub(crate) fn export_profile_csaf(
    repo: &Path,
    publisher: &str,
    trust_root: &Path,
    profile_name: &str,
    catalog_hash: Option<&str>,
    companions: &[CompanionRepo],
) -> Result<Value> {
    let key = read_trust_root(trust_root)?;
    let (mut catalog, hash) = read_verified_catalog(repo, publisher, &key, catalog_hash)?;
    let profile = catalog
        .release_profile(profile_name)
        .with_context(|| format!("profile {profile_name:?} not found in catalog {hash}"))?
        .clone();
    let packages = load_profile_packages(repo, &mut catalog, profile_name, &profile, companions)?;
    let generated_at = deterministic_timestamp()?;
    build_csaf_document(
        publisher,
        catalog.track().as_str(),
        catalog.sequence(),
        &hash,
        profile_name,
        &profile,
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
    composition_packages: &[Published],
    generated_at: &str,
) -> Result<Value> {
    let mut product_ids: BTreeMap<(&str, &str), String> = BTreeMap::new();
    let mut full_product_names = Vec::new();

    for pkg in composition_packages {
        let manifest = &pkg.manifest;
        let version = manifest.version.to_string();
        let pid = format!("cps:{}:{}@{version}", manifest.publisher, manifest.name);
        let purl = package_purl(
            &manifest.publisher,
            &manifest.name,
            &version,
            manifest
                .architecture
                .as_deref()
                .or(Some(profile.architecture.as_str())),
        );
        product_ids.insert(
            (manifest.publisher.as_str(), manifest.name.as_str()),
            pid.clone(),
        );
        full_product_names.push(json!({
            "name": format!("cps://{}/{}@{version}", manifest.publisher, manifest.name),
            "product_id": pid,
            "product_identification_helper": {
                "purl": purl,
                "hashes": [{
                    "filename": format!("{}.manifest.kdl", manifest.name),
                    "file_hashes": [{
                        "algorithm": "sha256",
                        "value": pkg.sha256,
                    }]
                }]
            }
        }));
    }

    // Fallback for unit-test profiles constructed without Published manifests.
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
                .with_context(|| {
                    format!(
                        "cannot determine version for advisory {} product {}/{}",
                        advisory.id, advisory.publisher, advisory.package
                    )
                })?;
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

    let mut threats = Vec::new();
    let mut emitted_cvss_v3 = false;
    if let Some(cvss) = &advisory.cvss {
        if let Some(parsed) = parse_cvss_v3(cvss) {
            obj.insert(
                "scores".to_owned(),
                json!([{
                    "products": [product_id],
                    "cvss_v3": {
                        "version": parsed.version,
                        "vectorString": cvss,
                        "baseScore": parsed.base_score,
                        "baseSeverity": parsed.base_severity,
                    }
                }]),
            );
            emitted_cvss_v3 = true;
        } else {
            // Preserve CVSS 4.0 or non-CVSSv3 strings cleanly without emitting an invalid cvss_v3 object.
            notes.push(json!({
                "category": "other",
                "title": "CVSS",
                "text": cvss,
            }));
        }
    }

    let mut has_impact_statement = false;
    if advisory.status == AdvisoryStatus::NotAffected {
        if let Some(justification) = &advisory.justification {
            obj.insert(
                "flags".to_owned(),
                json!([{
                    "label": justification,
                    "product_ids": [product_id],
                }]),
            );
            has_impact_statement = true;
        } else {
            // CSAF 2.0 mandatory test 6.1.27.9 requires a flag or an impact threat
            // for every known_not_affected product.
            threats.push(json!({
                "category": "impact",
                "details": advisory.summary,
                "product_ids": [product_id],
            }));
            has_impact_statement = true;
        }
    }

    if !emitted_cvss_v3
        && let Some(sev) = advisory.severity
        && !(advisory.status == AdvisoryStatus::NotAffected
            && has_impact_statement
            && !threats.is_empty())
    {
        threats.push(json!({
            "category": "impact",
            "details": match &advisory.cvss {
                Some(cvss) => format!("severity={} ({cvss})", sev.as_str()),
                None => format!("severity={}", sev.as_str()),
            },
            "product_ids": [product_id],
        }));
    }

    obj.insert("notes".to_owned(), Value::Array(notes));
    if !threats.is_empty() {
        obj.insert("threats".to_owned(), Value::Array(threats));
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

struct CvssV3Score {
    version: &'static str,
    base_score: f64,
    base_severity: &'static str,
}

/// Parse a CVSS 3.0 or 3.1 vector string and compute its FIRST.org base score
/// and qualitative severity rating.
fn parse_cvss_v3(vector: &str) -> Option<CvssV3Score> {
    let (version, rest) = if let Some(rest) = vector.strip_prefix("CVSS:3.1/") {
        ("3.1", rest)
    } else {
        ("3.0", vector.strip_prefix("CVSS:3.0/")?)
    };

    let mut av = None;
    let mut ac = None;
    let mut pr = None;
    let mut ui = None;
    let mut scope_changed = None;
    let mut c = None;
    let mut i = None;
    let mut a = None;

    for part in rest.split('/') {
        let (k, v) = part.split_once(':')?;
        match k {
            "AV" => {
                av = Some(match v {
                    "N" => 0.85,
                    "A" => 0.62,
                    "L" => 0.55,
                    "P" => 0.20,
                    _ => return None,
                })
            }
            "AC" => {
                ac = Some(match v {
                    "L" => 0.77,
                    "H" => 0.44,
                    _ => return None,
                })
            }
            "PR" => pr = Some(v),
            "UI" => {
                ui = Some(match v {
                    "N" => 0.85,
                    "R" => 0.62,
                    _ => return None,
                })
            }
            "S" => {
                scope_changed = Some(match v {
                    "U" => false,
                    "C" => true,
                    _ => return None,
                })
            }
            "C" => c = Some(cia_weight(v)?),
            "I" => i = Some(cia_weight(v)?),
            "A" => a = Some(cia_weight(v)?),
            _ => {}
        }
    }

    let av = av?;
    let ac = ac?;
    let ui = ui?;
    let changed = scope_changed?;
    let pr = match (pr?, changed) {
        ("N", _) => 0.85,
        ("L", false) => 0.62,
        ("L", true) => 0.68,
        ("H", false) => 0.27,
        ("H", true) => 0.50,
        _ => return None,
    };
    let iss = 1.0 - (1.0 - c?) * (1.0 - i?) * (1.0 - a?);
    let impact = if changed {
        7.52 * (iss - 0.029) - 3.25 * (iss - 0.02).powf(15.0)
    } else {
        6.42 * iss
    };
    let exploitability = 8.22 * av * ac * pr * ui;
    let base_score = if impact <= 0.0 {
        0.0
    } else if changed {
        cvss_roundup((1.08 * (impact + exploitability)).min(10.0))
    } else {
        cvss_roundup((impact + exploitability).min(10.0))
    };
    let base_severity = if base_score == 0.0 {
        "NONE"
    } else if base_score < 4.0 {
        "LOW"
    } else if base_score < 7.0 {
        "MEDIUM"
    } else if base_score < 9.0 {
        "HIGH"
    } else {
        "CRITICAL"
    };
    Some(CvssV3Score {
        version,
        base_score,
        base_severity,
    })
}

fn cia_weight(v: &str) -> Option<f64> {
    match v {
        "N" => Some(0.0),
        "L" => Some(0.22),
        "H" => Some(0.56),
        _ => None,
    }
}

/// CVSS 3.1 Appendix A `Roundup` function (round up to nearest 0.1).
fn cvss_roundup(input: f64) -> f64 {
    let int_input = (input * 100_000.0).round() as i64;
    if int_input % 10_000 == 0 {
        (int_input as f64) / 100_000.0
    } else {
        (((int_input / 10_000) + 1) as f64) / 10.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{model::Version, repo::AdvisorySeverity};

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
    fn cvss_v3_calculator_matches_first_org_vectors() {
        let crit = parse_cvss_v3("CVSS:3.1/AV:N/AC:L/PR:N/UI:N/S:U/C:H/I:H/A:H").unwrap();
        assert_eq!(crit.version, "3.1");
        assert_eq!(crit.base_score, 9.8);
        assert_eq!(crit.base_severity, "CRITICAL");

        let xss = parse_cvss_v3("CVSS:3.1/AV:N/AC:L/PR:N/UI:R/S:C/C:L/I:L/A:N").unwrap();
        assert_eq!(xss.base_score, 6.1);
        assert_eq!(xss.base_severity, "MEDIUM");

        let zero = parse_cvss_v3("CVSS:3.0/AV:L/AC:H/PR:H/UI:R/S:U/C:N/I:N/A:N").unwrap();
        assert_eq!(zero.version, "3.0");
        assert_eq!(zero.base_score, 0.0);
        assert_eq!(zero.base_severity, "NONE");

        assert!(
            parse_cvss_v3("CVSS:4.0/AV:N/AC:L/AT:N/PR:N/UI:N/VC:H/VI:H/VA:H/SC:N/SI:N/SA:N")
                .is_none()
        );
    }

    #[test]
    fn csaf_vex_maps_cvss_scores_raw_cvss_and_not_affected_impact() -> Result<()> {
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
                    severity: None,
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
                // not_affected without justification or severity must still emit an impact threat
                // to satisfy CSAF 2.0 mandatory test 6.1.27.9, and preserve CVSS 4.0 in notes.
                ReleaseAdvisory {
                    id: "CPS-2026-03".to_owned(),
                    package: "library/runtime".to_owned(),
                    publisher: "canopa".to_owned(),
                    status: AdvisoryStatus::NotAffected,
                    affected: "*".to_owned(),
                    fixed: None,
                    summary: "Not reachable in Canopa configuration".to_owned(),
                    action: None,
                    cves: vec!["CVE-2026-33333".to_owned()],
                    severity: None,
                    cvss: Some(
                        "CVSS:4.0/AV:N/AC:L/AT:N/PR:N/UI:N/VC:H/VI:H/VA:H/SC:N/SI:N/SA:N"
                            .to_owned(),
                    ),
                    justification: None,
                    published: None,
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
        assert_eq!(vulns.len(), 3);

        // CVSS 3.1 derives both baseScore and baseSeverity even when advisory.severity is None.
        assert_eq!(vulns[0]["cve"], "CVE-2026-11111");
        assert_eq!(vulns[0]["scores"][0]["cvss_v3"]["baseScore"], 9.8);
        assert_eq!(vulns[0]["scores"][0]["cvss_v3"]["baseSeverity"], "CRITICAL");
        assert_eq!(vulns[0]["remediations"][0]["details"], "Restart services");

        assert_eq!(vulns[1]["flags"][0]["label"], "vulnerable_code_not_present");

        // CSAF 6.1.27.9 impact threat and CVSS 4.0 note preserved.
        assert_eq!(vulns[2]["threats"][0]["category"], "impact");
        assert_eq!(
            vulns[2]["threats"][0]["details"],
            "Not reachable in Canopa configuration"
        );
        assert!(vulns[2].get("scores").is_none());
        let notes = vulns[2]["notes"].as_array().unwrap();
        assert!(
            notes
                .iter()
                .any(|n| n["title"] == "CVSS"
                    && n["text"].as_str().unwrap().starts_with("CVSS:4.0/"))
        );
        Ok(())
    }
}
