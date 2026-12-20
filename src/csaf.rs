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
    AdvisoryStatus, Catalog, Published, ReleaseAdvisory, ReleaseProfile, is_valid_cve_id,
    load_catalog_packages, pinned_publisher, read_trust_root, read_verified_catalog,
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

/// Export signed advisories for `profile_name` as a CSAF 2.0 `csaf_vex` JSON
/// document dated `generated_at` (see [`deterministic_timestamp`]). The same
/// verified inputs, date, and CPS version always give the same document, so an
/// offline recipient can check an export by regenerating it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn export_profile_csaf(
    repo: &Path,
    publisher: &str,
    trust_root: &Path,
    profile_name: &str,
    catalog_hash: Option<&str>,
    companions: &[CompanionRepo],
    generated_at: &str,
) -> Result<Value> {
    let key = read_trust_root(trust_root)?;
    let (mut catalog, hash) = read_verified_catalog(repo, publisher, &key, catalog_hash)?;
    let profile = catalog
        .release_profile(profile_name)
        .with_context(|| format!("profile {profile_name:?} not found in catalog {hash}"))?
        .clone();
    let packages = load_profile_packages(repo, &mut catalog, profile_name, &profile, companions)?;
    build_csaf_document(
        publisher,
        catalog.track().as_str(),
        catalog.sequence(),
        &hash,
        profile_name,
        &profile,
        &packages,
        generated_at,
    )
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum VulnGroupKey {
    Cve(String),
    Standalone(String, String),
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
    ensure!(
        !profile.advisories.is_empty(),
        "profile {profile_name:?} has no signed advisories to export as CSAF 2.0 VEX"
    );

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

    // Group advisories sharing a primary CVE into one CSAF vulnerability entry
    // to satisfy CSAF 2.0 section 6.1.23 (no duplicate `cve` values).
    let mut grouped: BTreeMap<VulnGroupKey, Vec<(&ReleaseAdvisory, String)>> = BTreeMap::new();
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
        let key = match advisory.cves.iter().find(|id| is_valid_cve_id(id)) {
            Some(cve) => VulnGroupKey::Cve(cve.clone()),
            None => VulnGroupKey::Standalone(advisory.id.clone(), advisory.package.clone()),
        };
        grouped.entry(key).or_default().push((advisory, pid));
    }

    let vulnerabilities: Vec<Value> = grouped
        .into_iter()
        .map(|(key, entries)| {
            let primary_cve = match &key {
                VulnGroupKey::Cve(cve) => Some(cve.as_str()),
                VulnGroupKey::Standalone(_, _) => None,
            };
            csaf_vulnerability_group(primary_cve, &entries, generated_at)
        })
        .collect::<Result<Vec<_>>>()?;

    // Each per-catalog tracking ID is a fresh CSAF document, so its revision
    // history starts at version "1" per CSAF 2.0 section 6.1.21.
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
                "version": "1",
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
                    "number": "1",
                    "summary": format!("Signed catalog {catalog_hash} (sequence {sequence})"),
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

fn csaf_vulnerability_group(
    primary_cve: Option<&str>,
    entries: &[(&ReleaseAdvisory, String)],
    fallback_date: &str,
) -> Result<Value> {
    let mut seen_ids: BTreeSet<(&str, &str)> = BTreeSet::new();
    let mut ids = Vec::new();
    let mut seen_status: BTreeMap<&str, (AdvisoryStatus, &str)> = BTreeMap::new();
    let mut fixed_products: BTreeSet<&str> = BTreeSet::new();
    let mut not_affected_products: BTreeSet<&str> = BTreeSet::new();
    let mut under_investigation_products: BTreeSet<&str> = BTreeSet::new();
    let mut notes: Vec<Value> = Vec::new();
    let mut seen_descriptions: BTreeSet<&str> = BTreeSet::new();
    let mut seen_cvss_notes: BTreeSet<&str> = BTreeSet::new();
    let mut cvss_scores: BTreeMap<(&'static str, &str), (CvssV3Score, BTreeSet<&str>)> =
        BTreeMap::new();
    let mut flags_by_label: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    let mut threats: Vec<Value> = Vec::new();
    let mut remediations_by_action: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    let mut earliest_date: Option<(Timestamp, &str)> = None;

    for (advisory, product_id) in entries {
        if seen_ids.insert(("CPS Advisory ID", advisory.id.as_str())) {
            ids.push(json!({
                "system_name": "CPS Advisory ID",
                "text": advisory.id,
            }));
        }
        for alias in &advisory.cves {
            let system = if is_valid_cve_id(alias) {
                "CVE"
            } else if alias.starts_with("GHSA-") {
                "GHSA"
            } else {
                "External"
            };
            if seen_ids.insert((system, alias.as_str())) {
                ids.push(json!({
                    "system_name": system,
                    "text": alias,
                }));
            }
        }

        if let Some(&(existing_status, existing_id)) = seen_status.get(product_id.as_str()) {
            ensure!(
                existing_status == advisory.status,
                "conflicting advisory statuses for {product_id}{}: {} says {} while {} says {}",
                primary_cve
                    .map(|cve| format!(" ({cve})"))
                    .unwrap_or_default(),
                existing_id,
                existing_status.as_str(),
                advisory.id,
                advisory.status.as_str(),
            );
        } else {
            seen_status.insert(product_id.as_str(), (advisory.status, advisory.id.as_str()));
        }

        match advisory.status {
            AdvisoryStatus::Fixed => {
                fixed_products.insert(product_id.as_str());
            }
            AdvisoryStatus::NotAffected => {
                not_affected_products.insert(product_id.as_str());
            }
            AdvisoryStatus::UnderInvestigation => {
                under_investigation_products.insert(product_id.as_str());
            }
        }

        if seen_descriptions.insert(advisory.summary.as_str()) {
            notes.push(json!({
                "category": "description",
                "text": advisory.summary,
            }));
        }
        if advisory.affected != "*" {
            notes.push(json!({
                "category": "details",
                "title": "Affected Version Range",
                "text": format!("cps://{}/{} {}", advisory.publisher, advisory.package, advisory.affected),
            }));
        }

        if let Some(published) = advisory.published.as_deref() {
            let instant: Timestamp = published
                .parse()
                .with_context(|| format!("invalid advisory publication timestamp {published:?}"))?;
            if earliest_date.is_none_or(|(current, _)| instant < current) {
                earliest_date = Some((instant, published));
            }
        }

        let mut emitted_cvss_v3 = false;
        if let Some(cvss) = &advisory.cvss {
            if let Some(parsed) = parse_cvss_v3(cvss) {
                let entry = cvss_scores
                    .entry((parsed.version, cvss.as_str()))
                    .or_insert_with(|| (parsed, BTreeSet::new()));
                entry.1.insert(product_id.as_str());
                emitted_cvss_v3 = true;
            } else if seen_cvss_notes.insert(cvss.as_str()) {
                notes.push(json!({
                    "category": "other",
                    "title": "CVSS",
                    "text": cvss,
                }));
            }
        }

        let mut emitted_not_affected_threat = false;
        if advisory.status == AdvisoryStatus::NotAffected {
            if let Some(justification) = &advisory.justification {
                flags_by_label
                    .entry(justification.as_str())
                    .or_default()
                    .insert(product_id.as_str());
            } else {
                // CSAF 2.0 mandatory test 6.1.27.9 requires a flag or an impact
                // threat for every known_not_affected product.
                threats.push(json!({
                    "category": "impact",
                    "details": advisory.summary,
                    "product_ids": [product_id],
                }));
                emitted_not_affected_threat = true;
            }
        }

        if !emitted_cvss_v3
            && let Some(sev) = advisory.severity
            && !emitted_not_affected_threat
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

        if let Some(action) = &advisory.action {
            remediations_by_action
                .entry(action.as_str())
                .or_default()
                .insert(product_id.as_str());
        }
    }

    let mut product_status = serde_json::Map::new();
    if !fixed_products.is_empty() {
        product_status.insert(
            "fixed".to_owned(),
            json!(fixed_products.into_iter().collect::<Vec<_>>()),
        );
    }
    if !not_affected_products.is_empty() {
        product_status.insert(
            "known_not_affected".to_owned(),
            json!(not_affected_products.into_iter().collect::<Vec<_>>()),
        );
    }
    if !under_investigation_products.is_empty() {
        product_status.insert(
            "under_investigation".to_owned(),
            json!(under_investigation_products.into_iter().collect::<Vec<_>>()),
        );
    }

    let mut obj = serde_json::Map::new();
    if let Some(cve) = primary_cve {
        obj.insert("cve".to_owned(), Value::String(cve.to_owned()));
    }
    obj.insert("ids".to_owned(), Value::Array(ids));
    obj.insert(
        "title".to_owned(),
        Value::String(entries[0].0.summary.clone()),
    );
    obj.insert("notes".to_owned(), Value::Array(notes));
    obj.insert("product_status".to_owned(), Value::Object(product_status));
    obj.insert(
        "release_date".to_owned(),
        Value::String(
            earliest_date
                .map(|(_, raw)| raw)
                .unwrap_or(fallback_date)
                .to_owned(),
        ),
    );

    if !cvss_scores.is_empty() {
        let scores: Vec<Value> = cvss_scores
            .into_iter()
            .map(|((_, vector), (parsed, products))| {
                json!({
                    "products": products.into_iter().collect::<Vec<_>>(),
                    "cvss_v3": {
                        "version": parsed.version,
                        "vectorString": vector,
                        "baseScore": parsed.base_score,
                        "baseSeverity": parsed.base_severity,
                    }
                })
            })
            .collect();
        obj.insert("scores".to_owned(), Value::Array(scores));
    }

    if !flags_by_label.is_empty() {
        let flags: Vec<Value> = flags_by_label
            .into_iter()
            .map(|(label, products)| {
                json!({
                    "label": label,
                    "product_ids": products.into_iter().collect::<Vec<_>>(),
                })
            })
            .collect();
        obj.insert("flags".to_owned(), Value::Array(flags));
    }

    if !threats.is_empty() {
        obj.insert("threats".to_owned(), Value::Array(threats));
    }

    if !remediations_by_action.is_empty() {
        let remediations: Vec<Value> = remediations_by_action
            .into_iter()
            .map(|(action, products)| {
                json!({
                    "category": "vendor_fix",
                    "details": action,
                    "product_ids": products.into_iter().collect::<Vec<_>>(),
                })
            })
            .collect();
        obj.insert("remediations".to_owned(), Value::Array(remediations));
    }

    Ok(Value::Object(obj))
}

#[derive(Clone, Copy)]
struct CvssV3Score {
    version: &'static str,
    base_score: f64,
    base_severity: &'static str,
}

/// Optional CVSS 3.x temporal and environmental metrics in canonical spec order.
const CVSS_V3_OPTIONAL_METRICS: &[(&str, &[&str])] = &[
    ("E", &["X", "U", "P", "F", "H"]),
    ("RL", &["X", "O", "T", "W", "U"]),
    ("RC", &["X", "U", "R", "C"]),
    ("CR", &["X", "L", "M", "H"]),
    ("IR", &["X", "L", "M", "H"]),
    ("AR", &["X", "L", "M", "H"]),
    ("MAV", &["X", "N", "A", "L", "P"]),
    ("MAC", &["X", "L", "H"]),
    ("MPR", &["X", "N", "L", "H"]),
    ("MUI", &["X", "N", "R"]),
    ("MS", &["X", "U", "C"]),
    ("MC", &["X", "N", "L", "H"]),
    ("MI", &["X", "N", "L", "H"]),
    ("MA", &["X", "N", "L", "H"]),
];

/// Parse a canonical CVSS 3.0 or 3.1 vector string (enforcing strict FIRST.org
/// metric order, rejecting duplicates and unknown keys) and compute its base
/// score and qualitative severity rating.
fn parse_cvss_v3(vector: &str) -> Option<CvssV3Score> {
    let (version, rest) = if let Some(rest) = vector.strip_prefix("CVSS:3.1/") {
        ("3.1", rest)
    } else {
        ("3.0", vector.strip_prefix("CVSS:3.0/")?)
    };

    let parts: Vec<&str> = rest.split('/').collect();
    if parts.len() < 8 {
        return None;
    }

    fn parse_pair<'a>(part: &'a str, expected_key: &str) -> Option<&'a str> {
        let (k, v) = part.split_once(':')?;
        (k == expected_key).then_some(v)
    }

    // Enforce canonical base metric order: AV, AC, PR, UI, S, C, I, A.
    let av = match parse_pair(parts[0], "AV")? {
        "N" => 0.85,
        "A" => 0.62,
        "L" => 0.55,
        "P" => 0.20,
        _ => return None,
    };
    let ac = match parse_pair(parts[1], "AC")? {
        "L" => 0.77,
        "H" => 0.44,
        _ => return None,
    };
    let pr_raw = parse_pair(parts[2], "PR")?;
    let ui = match parse_pair(parts[3], "UI")? {
        "N" => 0.85,
        "R" => 0.62,
        _ => return None,
    };
    let changed = match parse_pair(parts[4], "S")? {
        "U" => false,
        "C" => true,
        _ => return None,
    };
    let c = cia_weight(parse_pair(parts[5], "C")?)?;
    let i = cia_weight(parse_pair(parts[6], "I")?)?;
    let a = cia_weight(parse_pair(parts[7], "A")?)?;

    // Validate any trailing temporal/environmental metrics in strict canonical order,
    // with no duplicates and no unknown metric keys or values.
    let mut opt_idx = 0usize;
    for part in &parts[8..] {
        let (k, v) = part.split_once(':')?;
        let pos = CVSS_V3_OPTIONAL_METRICS[opt_idx..]
            .iter()
            .position(|(name, _)| *name == k)?;
        let absolute = opt_idx + pos;
        if !CVSS_V3_OPTIONAL_METRICS[absolute].1.contains(&v) {
            return None;
        }
        opt_idx = absolute + 1;
    }

    let pr = match (pr_raw, changed) {
        ("N", _) => 0.85,
        ("L", false) => 0.62,
        ("L", true) => 0.68,
        ("H", false) => 0.27,
        ("H", true) => 0.50,
        _ => return None,
    };
    let iss = 1.0 - (1.0 - c) * (1.0 - i) * (1.0 - a);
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
    fn cvss_v3_calculator_enforces_canonical_order_and_rejects_duplicates() {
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

        // Canonical temporal metrics allowed after base metrics.
        assert!(parse_cvss_v3("CVSS:3.1/AV:N/AC:L/PR:N/UI:N/S:U/C:H/I:H/A:H/E:P/RL:O").is_some());

        // Out-of-order, duplicate, unknown keys, and CVSS 4.0 must be rejected.
        for invalid in [
            "CVSS:3.1/AC:L/AV:N/PR:N/UI:N/S:U/C:H/I:H/A:H",
            "CVSS:3.1/AV:N/AC:L/PR:N/UI:N/S:U/C:H/I:H/A:H/AV:L",
            "CVSS:3.1/AV:N/AC:L/PR:N/UI:N/S:U/C:H/I:H/A:H/FOO:BAR",
            "CVSS:3.1/AV:N/AC:L/PR:N/UI:N/S:U/C:H/I:H/A:H/RL:O/E:P",
            "CVSS:4.0/AV:N/AC:L/AT:N/PR:N/UI:N/VC:H/VI:H/VA:H/SC:N/SI:N/SA:N",
        ] {
            assert!(parse_cvss_v3(invalid).is_none(), "{invalid}");
        }
    }

    #[test]
    fn csaf_vex_groups_shared_cves_starts_at_revision_1_and_rejects_empty() -> Result<()> {
        let empty = ReleaseProfile {
            architecture: "x86_64".to_owned(),
            facets: BTreeMap::new(),
            variants: BTreeMap::new(),
            facet_overrides: Default::default(),
            companions: Vec::new(),
            roots: BTreeMap::new(),
            composition: BTreeMap::new(),
            elf_library_dirs: Vec::new(),
            elf_symbol_versions: false,
            elf_require_declarations: false,
            rollout_percentage: None,
            advisories: Vec::new(),
        };
        assert!(
            build_csaf_document(
                "canopa",
                "2027",
                42,
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "server",
                &empty,
                &[],
                "2026-12-16T00:00:00Z",
            )
            .is_err()
        );

        let profile = ReleaseProfile {
            architecture: "x86_64".to_owned(),
            facets: BTreeMap::new(),
            variants: BTreeMap::new(),
            facet_overrides: Default::default(),
            companions: Vec::new(),
            roots: BTreeMap::from([
                ("library/runtime".to_owned(), "2.0.0-0".parse::<Version>()?),
                ("library/compat".to_owned(), "1.0.0-0".parse::<Version>()?),
            ]),
            composition: BTreeMap::new(),
            elf_library_dirs: Vec::new(),
            elf_symbol_versions: false,
            elf_require_declarations: false,
            rollout_percentage: None,
            advisories: vec![
                // Two packages sharing the same CVE must group into a single CSAF vulnerability.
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
                    id: "CPS-2026-01".to_owned(),
                    package: "library/compat".to_owned(),
                    publisher: "canopa".to_owned(),
                    status: AdvisoryStatus::NotAffected,
                    affected: "*".to_owned(),
                    fixed: None,
                    summary: "Optional module not compiled".to_owned(),
                    action: None,
                    cves: vec!["CVE-2026-11111".to_owned()],
                    severity: Some(AdvisorySeverity::Medium),
                    cvss: None,
                    justification: Some("vulnerable_code_not_present".to_owned()),
                    // Earlier instant than 00:00:00Z despite sorting later lexicographically.
                    published: Some("2026-12-15T01:00:00+02:00".to_owned()),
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
            42,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "server",
            &profile,
            &[],
            "2026-12-16T00:00:00Z",
        )?;

        assert_eq!(doc["document"]["csaf_version"], "2.0");
        assert_eq!(doc["document"]["category"], "csaf_vex");
        // Document revision starts at 1 even when catalog sequence is 42 (CSAF §6.1.21).
        assert_eq!(doc["document"]["tracking"]["version"], "1");
        assert_eq!(
            doc["document"]["tracking"]["revision_history"][0]["number"],
            "1"
        );

        let vulns = doc["vulnerabilities"].as_array().unwrap();
        // 3 advisories collapse into 2 vulnerability entries (shared CVE-2026-11111 grouped).
        assert_eq!(vulns.len(), 2);

        let shared = &vulns[0];
        assert_eq!(shared["cve"], "CVE-2026-11111");
        assert_eq!(
            shared["product_status"]["fixed"],
            json!(["cps:canopa:library/runtime@2.0.0-0"])
        );
        assert_eq!(
            shared["product_status"]["known_not_affected"],
            json!(["cps:canopa:library/compat@1.0.0-0"])
        );
        assert_eq!(shared["scores"][0]["cvss_v3"]["baseScore"], 9.8);
        assert_eq!(shared["scores"][0]["cvss_v3"]["baseSeverity"], "CRITICAL");
        assert_eq!(shared["flags"][0]["label"], "vulnerable_code_not_present");
        assert_eq!(shared["remediations"][0]["details"], "Restart services");
        assert_eq!(shared["release_date"], "2026-12-15T01:00:00+02:00");

        // CSAF 6.1.27.9 impact threat and CVSS 4.0 note preserved.
        let second = &vulns[1];
        assert_eq!(second["threats"][0]["category"], "impact");
        assert_eq!(
            second["threats"][0]["details"],
            "Not reachable in Canopa configuration"
        );
        assert!(second.get("scores").is_none());
        let notes = second["notes"].as_array().unwrap();
        assert!(notes.iter().any(|n| {
            n["title"] == "CVSS" && n["text"].as_str().unwrap().starts_with("CVSS:4.0/")
        }));
        Ok(())
    }

    #[test]
    fn csaf_rejects_conflicting_statuses_for_same_product_and_cve() -> Result<()> {
        let mut roots = BTreeMap::new();
        roots.insert("library/runtime".to_owned(), "2.0.0-0".parse()?);
        let profile = ReleaseProfile {
            architecture: "x86_64".to_owned(),
            roots,
            facets: BTreeMap::new(),
            variants: BTreeMap::new(),
            facet_overrides: BTreeSet::new(),
            composition: BTreeMap::new(),
            companions: Vec::new(),
            elf_library_dirs: Vec::new(),
            elf_symbol_versions: false,
            elf_require_declarations: false,
            rollout_percentage: None,
            advisories: vec![
                ReleaseAdvisory {
                    id: "CPS-2026-10".to_owned(),
                    package: "library/runtime".to_owned(),
                    publisher: "canopa".to_owned(),
                    status: AdvisoryStatus::Fixed,
                    affected: "<2.0.0-0".to_owned(),
                    fixed: Some("2.0.0-0".parse()?),
                    summary: "Fixed in 2.0.0".to_owned(),
                    action: None,
                    cves: vec!["CVE-2026-44444".to_owned()],
                    severity: None,
                    cvss: None,
                    justification: None,
                    published: None,
                },
                ReleaseAdvisory {
                    id: "CPS-2026-11".to_owned(),
                    package: "library/runtime".to_owned(),
                    publisher: "canopa".to_owned(),
                    status: AdvisoryStatus::UnderInvestigation,
                    affected: "*".to_owned(),
                    fixed: None,
                    summary: "Still triaging".to_owned(),
                    action: None,
                    cves: vec!["CVE-2026-44444".to_owned()],
                    severity: None,
                    cvss: None,
                    justification: None,
                    published: None,
                },
            ],
        };

        let err = build_csaf_document(
            "canopa",
            "2027",
            1,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "server",
            &profile,
            &[],
            "2026-12-16T00:00:00Z",
        )
        .unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("CPS-2026-10"), "error was: {message}");
        assert!(message.contains("CPS-2026-11"), "error was: {message}");
        Ok(())
    }

    #[test]
    fn advisory_validation_enforces_cve_format_while_keeping_other_aliases() -> Result<()> {
        let mut advisory = ReleaseAdvisory {
            id: "CPS-2026-20".to_owned(),
            package: "library/runtime".to_owned(),
            publisher: "canopa".to_owned(),
            status: AdvisoryStatus::UnderInvestigation,
            affected: "*".to_owned(),
            fixed: None,
            summary: "Triage".to_owned(),
            action: None,
            cves: vec![
                "GHSA-1111-2222-3333".to_owned(),
                "RUSTSEC-2026-0001".to_owned(),
            ],
            severity: None,
            cvss: None,
            justification: None,
            published: None,
        };
        advisory.validate()?;

        for bad in [
            "CVE-invalid",
            "CVE-2026-123",
            "CVE-26-1234",
            "CVE-2026-1234-1",
        ] {
            advisory.cves = vec![bad.to_owned()];
            assert!(advisory.validate().is_err(), "expected {bad} to fail");
        }
        advisory.cves = vec!["CVE-2026-1234".to_owned(), "CVE-2026-1234567".to_owned()];
        advisory.validate()?;
        Ok(())
    }
}
