//! Deterministic SBOM export (CycloneDX 1.6 and SPDX 2.3 JSON) for images,
//! portable image locks, and signed repository catalogs or release profiles.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use anyhow::{Context, Result};
use clap::ValueEnum;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    csaf::{CompanionRepo, deterministic_timestamp, load_profile_packages, package_purl},
    image::{Image, lock::read_image_lock},
    model::{Dependency, DependencyTarget, Manifest, VersionConstraint},
    repo::{Published, load_catalog_packages, read_trust_root, read_verified_catalog},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(crate) enum SbomFormat {
    /// CycloneDX 1.6 JSON
    #[value(name = "cyclonedx")]
    CycloneDx,
    /// SPDX 2.3 JSON
    #[value(name = "spdx")]
    Spdx,
}

#[derive(Clone, Debug)]
struct SbomSubject {
    name: String,
    version: Option<String>,
    description: String,
    properties: Vec<(String, String)>,
}

#[derive(Clone, Debug)]
struct SbomComponent {
    ref_id: String,
    publisher: String,
    name: String,
    version: String,
    upstream_version: Option<String>,
    architecture: Option<String>,
    summary: Option<String>,
    license: Option<String>,
    homepage: Option<String>,
    source_url: Option<String>,
    source_repo: Option<String>,
    manifest_sha256: String,
    attestation_sha256: Option<String>,
    catalog_sha256: Option<String>,
    depends_on: BTreeSet<String>,
}

/// Export an SBOM for an installed CPS image.
pub(crate) fn export_image_sbom(
    root: &Path,
    format: SbomFormat,
    include_provenance: bool,
) -> Result<Value> {
    let image = Image::open_query(root)?;
    let state = image.state()?;
    let installed_refs: BTreeMap<&str, Vec<(&Manifest, String)>> = state
        .installed
        .iter()
        .map(|(name, entry)| {
            let m = &entry.published.manifest;
            (
                name.as_str(),
                vec![(
                    m,
                    component_ref(&m.publisher, &m.name, &m.version.to_string()),
                )],
            )
        })
        .collect();
    let capability_providers = collect_capability_providers(
        state
            .installed
            .values()
            .map(|entry| &entry.published.manifest),
    );

    let mut components = Vec::with_capacity(state.installed.len());
    for entry in state.installed.values() {
        let mut comp = component_from_published(
            &entry.published,
            Some(state.settings.arch.as_str()),
            &installed_refs,
            &capability_providers,
        )?;
        if include_provenance
            && let Some(receipt) = image.read_build_receipt(&entry.published.sha256)?
        {
            comp.attestation_sha256 = Some(receipt.attestation().to_owned());
            comp.catalog_sha256 = Some(receipt.catalog().to_owned());
        }
        components.push(comp);
    }

    let mut properties = vec![
        ("cps:image:id".to_owned(), state.settings.id.clone()),
        ("cps:architecture".to_owned(), state.settings.arch.clone()),
    ];
    if let Some(profile) = state.publishers.release_profile() {
        properties.push(("cps:release-profile".to_owned(), profile.to_owned()));
    }
    let subject = SbomSubject {
        name: state.publishers.release_profile().map_or_else(
            || format!("cps-image-{}", state.settings.id),
            ToOwned::to_owned,
        ),
        version: Some(state.settings.revision.to_string()),
        description: format!("CPS image {} ({})", state.settings.id, state.settings.arch),
        properties,
    };
    render_sbom(&subject, components, format)
}

/// Export an SBOM from a portable image lock file without needing repository access.
pub(crate) fn export_lock_sbom(lock_path: &Path, format: SbomFormat) -> Result<Value> {
    let lock = read_image_lock(lock_path)?;
    let catalogs: BTreeMap<&str, &str> = lock
        .publishers
        .iter()
        .map(|p| (p.name.as_str(), p.catalog.as_str()))
        .collect();

    let components: Vec<SbomComponent> = lock
        .locked_packages()
        .map(|(name, publisher, version, manifest_sha256)| {
            let version = version.to_string();
            SbomComponent {
                ref_id: component_ref(publisher, name, &version),
                publisher: publisher.to_owned(),
                name: name.to_owned(),
                version,
                upstream_version: None,
                architecture: Some(lock.architecture.clone()),
                summary: None,
                license: None,
                homepage: None,
                source_url: None,
                source_repo: None,
                manifest_sha256: manifest_sha256.to_owned(),
                attestation_sha256: None,
                catalog_sha256: catalogs.get(publisher).map(|c| (*c).to_owned()),
                depends_on: BTreeSet::new(),
            }
        })
        .collect();

    let mut properties = vec![("cps:architecture".to_owned(), lock.architecture.clone())];
    if let Some(profile) = &lock.profile {
        properties.push(("cps:release-profile".to_owned(), profile.clone()));
    }
    let subject = SbomSubject {
        name: lock
            .profile
            .clone()
            .unwrap_or_else(|| "cps-locked-image".to_owned()),
        version: None,
        description: format!("CPS image lock ({})", lock.architecture),
        properties,
    };
    render_sbom(&subject, components, format)
}

/// Export an SBOM for a verified repository catalog or one of its signed release profiles.
#[allow(clippy::too_many_arguments)]
pub(crate) fn export_repo_sbom(
    repo: &Path,
    publisher: &str,
    trust_root: &Path,
    profile_name: Option<&str>,
    catalog_hash: Option<&str>,
    companions: &[CompanionRepo],
    format: SbomFormat,
    include_provenance: bool,
) -> Result<Value> {
    let key = read_trust_root(trust_root)?;
    let (mut catalog, hash) = read_verified_catalog(repo, publisher, &key, catalog_hash)?;

    let (selected, default_arch, subject_name, description): (
        Vec<Published>,
        Option<String>,
        String,
        String,
    ) = if let Some(name) = profile_name {
        let profile = catalog
            .release_profile(name)
            .with_context(|| format!("profile {name:?} not found in catalog {hash}"))?
            .clone();
        let pkgs = load_profile_packages(repo, &mut catalog, name, &profile, companions)?;
        (
            pkgs,
            Some(profile.architecture),
            format!("{publisher}/{name}"),
            format!(
                "CPS signed release profile {publisher}/{name} (track {}, catalog {})",
                catalog.track(),
                catalog.sequence()
            ),
        )
    } else {
        let all_packages = load_catalog_packages(repo, &mut catalog)?;
        let pkgs = all_packages
            .into_iter()
            .filter(|pkg| catalog.is_active(&pkg.manifest.id()))
            .collect();
        (
            pkgs,
            None,
            format!("{publisher}/{}", catalog.track()),
            format!(
                "CPS signed catalog {publisher} (track {}, sequence {})",
                catalog.track(),
                catalog.sequence()
            ),
        )
    };

    let mut present_refs: BTreeMap<&str, Vec<(&Manifest, String)>> = BTreeMap::new();
    for pkg in &selected {
        let m = &pkg.manifest;
        present_refs.entry(m.name.as_str()).or_default().push((
            m,
            component_ref(&m.publisher, &m.name, &m.version.to_string()),
        ));
    }
    let capability_providers =
        collect_capability_providers(selected.iter().map(|pkg| &pkg.manifest));

    let mut components = Vec::with_capacity(selected.len());
    for pkg in &selected {
        let mut comp = component_from_published(
            pkg,
            default_arch.as_deref(),
            &present_refs,
            &capability_providers,
        )?;
        if include_provenance && pkg.manifest.publisher == publisher {
            comp.catalog_sha256 = Some(hash.clone());
            if let Some(att) = catalog.attestation_digest(&pkg.manifest.id()) {
                comp.attestation_sha256 = Some(att.to_owned());
            }
        }
        components.push(comp);
    }

    let mut properties = vec![
        ("cps:publisher".to_owned(), publisher.to_owned()),
        ("cps:track".to_owned(), catalog.track().as_str().to_owned()),
        ("cps:catalog:sha256".to_owned(), hash.clone()),
    ];
    if let Some(name) = profile_name {
        properties.push(("cps:release-profile".to_owned(), name.to_owned()));
    }
    let subject = SbomSubject {
        name: subject_name,
        version: Some(catalog.sequence().to_string()),
        description,
        properties,
    };
    render_sbom(&subject, components, format)
}

fn component_ref(publisher: &str, name: &str, version: &str) -> String {
    format!("cps:{publisher}:{name}@{version}")
}

fn collect_capability_providers<'a>(
    manifests: impl IntoIterator<Item = &'a Manifest>,
) -> BTreeMap<&'a str, Vec<(&'a Manifest, String)>> {
    let mut providers: BTreeMap<&'a str, Vec<(&'a Manifest, String)>> = BTreeMap::new();
    for m in manifests {
        if m.provides.is_empty() {
            continue;
        }
        let ref_id = component_ref(&m.publisher, &m.name, &m.version.to_string());
        for capability in m.provides.keys() {
            providers
                .entry(capability.as_str())
                .or_default()
                .push((m, ref_id.clone()));
        }
    }
    providers
}

fn component_from_published(
    pkg: &Published,
    fallback_arch: Option<&str>,
    present_refs: &BTreeMap<&str, Vec<(&Manifest, String)>>,
    capability_providers: &BTreeMap<&str, Vec<(&Manifest, String)>>,
) -> Result<SbomComponent> {
    let m = &pkg.manifest;
    let version = m.version.to_string();
    let ref_id = component_ref(&m.publisher, &m.name, &version);
    let depends_on = resolved_dependencies(m, present_refs, capability_providers, &ref_id)?;
    Ok(SbomComponent {
        ref_id,
        publisher: m.publisher.clone(),
        name: m.name.clone(),
        version,
        upstream_version: m.upstream_version.clone(),
        architecture: m
            .architecture
            .clone()
            .or_else(|| fallback_arch.map(ToOwned::to_owned)),
        summary: m.summary.clone(),
        license: m.license.clone(),
        homepage: m.homepage.clone(),
        source_url: m.source_url.clone(),
        source_repo: m.source_repo.clone(),
        manifest_sha256: pkg.sha256.clone(),
        attestation_sha256: None,
        catalog_sha256: None,
        depends_on,
    })
}

fn resolved_dependencies(
    manifest: &Manifest,
    present: &BTreeMap<&str, Vec<(&Manifest, String)>>,
    capability_providers: &BTreeMap<&str, Vec<(&Manifest, String)>>,
    self_ref: &str,
) -> Result<BTreeSet<String>> {
    let mut deps = BTreeSet::new();
    let record = |deps: &mut BTreeSet<String>, target: &DependencyTarget| -> Result<()> {
        let Some(versions) = present.get(target.package.as_str()) else {
            return Ok(());
        };
        let constraint = VersionConstraint::parse(target.version.as_deref())?;
        for (provider, dep_ref) in versions {
            if dep_ref != self_ref && constraint.matches(&provider.version) {
                deps.insert(dep_ref.clone());
            }
        }
        Ok(())
    };
    for dep in &manifest.dependency {
        match dep {
            Dependency::Require(target)
            | Dependency::Recommend(target)
            | Dependency::Incorporate(target) => record(&mut deps, target)?,
            Dependency::RequireCapability(target) => {
                if let Some(providers) = capability_providers.get(target.package.as_str()) {
                    let constraint = VersionConstraint::parse(target.version.as_deref())?;
                    for (provider, dep_ref) in providers {
                        if dep_ref != self_ref
                            && provider.provides_capability(&target.package, &constraint)
                        {
                            deps.insert(dep_ref.clone());
                        }
                    }
                }
            }
            Dependency::RequireAny { alternatives } => {
                for alt in alternatives {
                    record(&mut deps, alt)?;
                }
            }
            Dependency::Conditional { target, predicate } => {
                if let Some(versions) = present.get(predicate.package.as_str()) {
                    let constraint = VersionConstraint::parse(predicate.version.as_deref())?;
                    if versions.iter().any(|(m, _)| constraint.matches(&m.version)) {
                        record(&mut deps, target)?;
                    }
                }
            }
            Dependency::Exclude(_) => {}
        }
    }
    Ok(deps)
}

fn render_sbom(
    subject: &SbomSubject,
    mut components: Vec<SbomComponent>,
    format: SbomFormat,
) -> Result<Value> {
    components.sort_by(|a, b| {
        (&a.publisher, &a.name, &a.version, &a.manifest_sha256).cmp(&(
            &b.publisher,
            &b.name,
            &b.version,
            &b.manifest_sha256,
        ))
    });
    let timestamp = deterministic_timestamp()?;
    let fingerprint = content_fingerprint(subject, &components);
    match format {
        SbomFormat::CycloneDx => Ok(render_cyclonedx(
            subject,
            &components,
            &timestamp,
            &fingerprint,
        )),
        SbomFormat::Spdx => Ok(render_spdx(subject, &components, &timestamp, &fingerprint)),
    }
}

fn content_fingerprint(subject: &SbomSubject, components: &[SbomComponent]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"cps-sbom-v1\n");
    hasher.update(subject.name.as_bytes());
    hasher.update(b"\n");
    if let Some(version) = &subject.version {
        hasher.update(version.as_bytes());
    }
    hasher.update(b"\n");
    for comp in components {
        hasher.update(comp.ref_id.as_bytes());
        hasher.update(b":");
        hasher.update(comp.manifest_sha256.as_bytes());
        hasher.update(b"\n");
    }
    hasher.finalize().into()
}

fn deterministic_uuid(bytes: &[u8; 32]) -> String {
    let mut uuid = [0u8; 16];
    uuid.copy_from_slice(&bytes[..16]);
    // Set version 5 (name-based SHA) and RFC 4122 variant bits.
    uuid[6] = (uuid[6] & 0x0f) | 0x50;
    uuid[8] = (uuid[8] & 0x3f) | 0x80;
    let h = hex::encode(uuid);
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

fn render_cyclonedx(
    subject: &SbomSubject,
    components: &[SbomComponent],
    timestamp: &str,
    fingerprint: &[u8; 32],
) -> Value {
    let root_ref = format!("cps-root:{}", subject.name);
    let mut root_component = serde_json::Map::new();
    root_component.insert("type".to_owned(), json!("operating-system"));
    root_component.insert("bom-ref".to_owned(), json!(root_ref));
    root_component.insert("name".to_owned(), json!(subject.name));
    if let Some(version) = &subject.version {
        root_component.insert("version".to_owned(), json!(version));
    }
    root_component.insert("description".to_owned(), json!(subject.description));
    if !subject.properties.is_empty() {
        root_component.insert(
            "properties".to_owned(),
            Value::Array(
                subject
                    .properties
                    .iter()
                    .map(|(name, value)| json!({ "name": name, "value": value }))
                    .collect(),
            ),
        );
    }

    let cdx_components: Vec<Value> = components
        .iter()
        .map(|comp| {
            let purl = package_purl(
                &comp.publisher,
                &comp.name,
                &comp.version,
                comp.architecture.as_deref(),
            );
            let mut obj = serde_json::Map::new();
            obj.insert("type".to_owned(), json!("library"));
            obj.insert("bom-ref".to_owned(), json!(comp.ref_id));
            obj.insert("supplier".to_owned(), json!({ "name": comp.publisher }));
            obj.insert("name".to_owned(), json!(comp.name));
            obj.insert("version".to_owned(), json!(comp.version));
            obj.insert("purl".to_owned(), json!(purl));
            if let Some(summary) = &comp.summary {
                obj.insert("description".to_owned(), json!(summary));
            }
            if let Some(license) = &comp.license {
                obj.insert("licenses".to_owned(), json!([{ "expression": license }]));
            }
            obj.insert(
                "hashes".to_owned(),
                json!([{
                    "alg": "SHA-256",
                    "content": comp.manifest_sha256,
                }]),
            );
            let mut refs = Vec::new();
            if let Some(url) = &comp.homepage {
                refs.push(json!({ "type": "website", "url": url }));
            }
            if let Some(url) = &comp.source_url {
                refs.push(json!({ "type": "distribution", "url": url }));
            }
            if let Some(url) = &comp.source_repo {
                refs.push(json!({ "type": "vcs", "url": url }));
            }
            if !refs.is_empty() {
                obj.insert("externalReferences".to_owned(), Value::Array(refs));
            }
            let mut props = vec![json!({
                "name": "cps:manifest:sha256",
                "value": comp.manifest_sha256,
            })];
            if let Some(upstream) = &comp.upstream_version {
                props.push(json!({ "name": "cps:upstream-version", "value": upstream }));
            }
            if let Some(catalog) = &comp.catalog_sha256 {
                props.push(json!({ "name": "cps:catalog:sha256", "value": catalog }));
            }
            if let Some(att) = &comp.attestation_sha256 {
                props.push(json!({ "name": "cps:attestation:sha256", "value": att }));
            }
            obj.insert("properties".to_owned(), Value::Array(props));
            Value::Object(obj)
        })
        .collect();

    let mut dependencies = Vec::with_capacity(components.len() + 1);
    dependencies.push(json!({
        "ref": root_ref,
        "dependsOn": components.iter().map(|c| c.ref_id.as_str()).collect::<Vec<_>>(),
    }));
    for comp in components {
        dependencies.push(json!({
            "ref": comp.ref_id,
            "dependsOn": comp.depends_on.iter().map(String::as_str).collect::<Vec<_>>(),
        }));
    }

    json!({
        "bomFormat": "CycloneDX",
        "specVersion": "1.6",
        "serialNumber": format!("urn:uuid:{}", deterministic_uuid(fingerprint)),
        "version": 1,
        "metadata": {
            "timestamp": timestamp,
            "tools": {
                "components": [{
                    "type": "application",
                    "name": env!("CARGO_PKG_NAME"),
                    "version": env!("CARGO_PKG_VERSION"),
                }]
            },
            "component": Value::Object(root_component),
        },
        "components": cdx_components,
        "dependencies": dependencies,
    })
}

fn spdx_id(prefix: &str, seed: &str) -> String {
    let sanitized: String = seed
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    // Append a short SHA-256 suffix of the raw seed so distinct package names
    // whose punctuation maps to the same sanitized string never collide.
    let suffix = &crate::model::digest(seed.as_bytes())[..8];
    format!("SPDXRef-{prefix}-{sanitized}-{suffix}")
}

fn render_spdx(
    subject: &SbomSubject,
    components: &[SbomComponent],
    timestamp: &str,
    fingerprint: &[u8; 32],
) -> Value {
    let doc_uuid = deterministic_uuid(fingerprint);
    let mut spdx_ids: BTreeMap<&str, String> = BTreeMap::new();
    let mut packages = Vec::with_capacity(components.len());

    for comp in components {
        let id = spdx_id("Package", &comp.ref_id);
        spdx_ids.insert(comp.ref_id.as_str(), id.clone());
        let purl = package_purl(
            &comp.publisher,
            &comp.name,
            &comp.version,
            comp.architecture.as_deref(),
        );
        let license = comp.license.as_deref().unwrap_or("NOASSERTION");
        let download = comp.source_url.as_deref().unwrap_or("NOASSERTION");
        let mut pkg = serde_json::Map::new();
        pkg.insert("SPDXID".to_owned(), json!(id));
        pkg.insert("name".to_owned(), json!(comp.name));
        pkg.insert("versionInfo".to_owned(), json!(comp.version));
        pkg.insert(
            "supplier".to_owned(),
            json!(format!("Organization: {}", comp.publisher)),
        );
        pkg.insert("downloadLocation".to_owned(), json!(download));
        pkg.insert("filesAnalyzed".to_owned(), json!(false));
        pkg.insert("licenseConcluded".to_owned(), json!(license));
        pkg.insert("licenseDeclared".to_owned(), json!(license));
        pkg.insert("copyrightText".to_owned(), json!("NOASSERTION"));
        if let Some(summary) = &comp.summary {
            pkg.insert("summary".to_owned(), json!(summary));
        }
        if let Some(homepage) = &comp.homepage {
            pkg.insert("homepage".to_owned(), json!(homepage));
        }
        pkg.insert(
            "checksums".to_owned(),
            json!([{
                "algorithm": "SHA256",
                "checksumValue": comp.manifest_sha256,
            }]),
        );
        let mut ext_refs = vec![json!({
            "referenceCategory": "PACKAGE-MANAGER",
            "referenceType": "purl",
            "referenceLocator": purl,
        })];
        if let Some(repo) = &comp.source_repo {
            ext_refs.push(json!({
                "referenceCategory": "OTHER",
                "referenceType": "vcs",
                "referenceLocator": repo,
            }));
        }
        if let Some(att) = &comp.attestation_sha256 {
            ext_refs.push(json!({
                "referenceCategory": "OTHER",
                "referenceType": "cps-attestation-sha256",
                "referenceLocator": att,
            }));
        }
        pkg.insert("externalRefs".to_owned(), Value::Array(ext_refs));
        packages.push(Value::Object(pkg));
    }

    let mut relationships = Vec::new();
    for comp in components {
        let pkg_id = &spdx_ids[comp.ref_id.as_str()];
        relationships.push(json!({
            "spdxElementId": "SPDXRef-DOCUMENT",
            "relationshipType": "DESCRIBES",
            "relatedSpdxElement": pkg_id,
        }));
        for dep in &comp.depends_on {
            if let Some(dep_id) = spdx_ids.get(dep.as_str()) {
                relationships.push(json!({
                    "spdxElementId": pkg_id,
                    "relationshipType": "DEPENDS_ON",
                    "relatedSpdxElement": dep_id,
                }));
            }
        }
    }

    json!({
        "spdxVersion": "SPDX-2.3",
        "dataLicense": "CC0-1.0",
        "SPDXID": "SPDXRef-DOCUMENT",
        "name": subject.name,
        "documentNamespace": format!("https://cps.invalid/spdx/{}/{doc_uuid}", subject.name),
        "creationInfo": {
            "created": timestamp,
            "creators": [format!("Tool: {}-{}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"))],
        },
        "comment": subject.description,
        "packages": packages,
        "relationships": relationships,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{apply, create_image, plan, test_support::Fixture};

    #[test]
    fn image_lock_and_repo_sbom_export_cyclonedx_and_spdx() -> Result<()> {
        let f = Fixture::new()?;
        f.package("library/base", "1.0.0-1", String::new())?;
        f.package(
            "apps/tool",
            "2.1.0-1",
            "    require \"library/base\" version=\">=1.0.0-0\"\n".into(),
        )?;
        create_image(
            &f.root,
            &f.repo,
            "canopa",
            &f.trust,
            "x86_64",
            crate::ImagePolicy::default(),
        )?;
        apply(
            &f.root,
            &plan(
                &f.root,
                crate::Request::Install {
                    packages: vec!["apps/tool".to_owned()],
                },
            )?,
        )?;

        let cdx = export_image_sbom(&f.root, SbomFormat::CycloneDx, true)?;
        assert_eq!(cdx["bomFormat"], "CycloneDX");
        assert_eq!(cdx["specVersion"], "1.6");
        let components = cdx["components"].as_array().unwrap();
        assert_eq!(components.len(), 2);
        assert_eq!(components[0]["name"], "apps/tool");
        assert_eq!(components[1]["name"], "library/base");
        assert_eq!(
            components[0]["purl"],
            "pkg:cps/canopa/apps/tool@2.1.0-1?arch=x86_64"
        );
        let deps = cdx["dependencies"].as_array().unwrap();
        let tool_deps = deps
            .iter()
            .find(|d| d["ref"] == "cps:canopa:apps/tool@2.1.0-1")
            .unwrap();
        assert_eq!(
            tool_deps["dependsOn"],
            json!(["cps:canopa:library/base@1.0.0-1"])
        );

        let spdx = export_image_sbom(&f.root, SbomFormat::Spdx, false)?;
        assert_eq!(spdx["spdxVersion"], "SPDX-2.3");
        assert_eq!(spdx["packages"].as_array().unwrap().len(), 2);
        let rels = spdx["relationships"].as_array().unwrap();
        assert!(rels.iter().any(|r| r["relationshipType"] == "DEPENDS_ON"));

        // Lock export produces the same package set offline.
        let lock = crate::capture_image_lock(&f.root)?;
        let lock_path = f.dir.path().join("image.lock.json");
        std::fs::write(&lock_path, serde_json::to_vec_pretty(&lock)?)?;
        let lock_cdx = export_lock_sbom(&lock_path, SbomFormat::CycloneDx)?;
        assert_eq!(lock_cdx["components"].as_array().unwrap().len(), 2);

        // Repo export works directly against the verified repository.
        let repo_cdx = export_repo_sbom(
            &f.repo,
            "canopa",
            &f.trust,
            None,
            None,
            &[],
            SbomFormat::CycloneDx,
            true,
        )?;
        assert_eq!(repo_cdx["components"].as_array().unwrap().len(), 2);
        // Serial number is deterministic across runs with the same content.
        let repo_cdx_2 = export_repo_sbom(
            &f.repo,
            "canopa",
            &f.trust,
            None,
            None,
            &[],
            SbomFormat::CycloneDx,
            true,
        )?;
        assert_eq!(repo_cdx["serialNumber"], repo_cdx_2["serialNumber"]);

        // Multi-version catalog SBOM resolves dependencies using version constraints.
        f.package("library/base", "2.0.0-1", String::new())?;
        f.package(
            "apps/legacy",
            "1.0.0-1",
            "    require \"library/base\" version=\"<2.0.0-0\"\n".into(),
        )?;
        let multi = export_repo_sbom(
            &f.repo,
            "canopa",
            &f.trust,
            None,
            None,
            &[],
            SbomFormat::CycloneDx,
            false,
        )?;
        let multi_deps = multi["dependencies"].as_array().unwrap();
        let legacy_deps = multi_deps
            .iter()
            .find(|d| d["ref"] == "cps:canopa:apps/legacy@1.0.0-1")
            .unwrap();
        assert_eq!(
            legacy_deps["dependsOn"],
            json!(["cps:canopa:library/base@1.0.0-1"])
        );

        // Capability providers and colliding sanitized names resolve cleanly in both formats.
        f.package(
            "library/foo-bar",
            "1.0.0-1",
            "    provides \"cap/desktop-runtime\" version=\"1.2.0-0\"\n".into(),
        )?;
        f.package(
            "library-foo/bar",
            "1.0.0-1",
            "    require-capability \"cap/desktop-runtime\" version=\">=1.0.0-0\"\n".into(),
        )?;
        let cap_cdx = export_repo_sbom(
            &f.repo,
            "canopa",
            &f.trust,
            None,
            None,
            &[],
            SbomFormat::CycloneDx,
            false,
        )?;
        let bar_deps = cap_cdx["dependencies"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["ref"] == "cps:canopa:library-foo/bar@1.0.0-1")
            .unwrap();
        assert_eq!(
            bar_deps["dependsOn"],
            json!(["cps:canopa:library/foo-bar@1.0.0-1"])
        );

        let cap_spdx = export_repo_sbom(
            &f.repo,
            "canopa",
            &f.trust,
            None,
            None,
            &[],
            SbomFormat::Spdx,
            false,
        )?;
        let spdx_pkgs = cap_spdx["packages"].as_array().unwrap();
        let foo_bar_id = spdx_pkgs
            .iter()
            .find(|p| p["name"] == "library/foo-bar")
            .unwrap()["SPDXID"]
            .as_str()
            .unwrap();
        let bar_id = spdx_pkgs
            .iter()
            .find(|p| p["name"] == "library-foo/bar")
            .unwrap()["SPDXID"]
            .as_str()
            .unwrap();
        assert_ne!(foo_bar_id, bar_id);
        let spdx_rels = cap_spdx["relationships"].as_array().unwrap();
        assert!(spdx_rels.iter().any(|r| {
            r["spdxElementId"] == bar_id
                && r["relationshipType"] == "DEPENDS_ON"
                && r["relatedSpdxElement"] == foo_bar_id
        }));

        // Verify source-repo emits VCS external references in both CycloneDX and SPDX.
        let vcs_manifest = "schema-version 1 kind=\"package-manifest\"\n\
            package \"apps/vcs\" publisher=\"canopa\" version=\"1.0.0-1\" \
            homepage=\"https://vcs.example.org/\" \
            source-repo=\"https://github.com/example/vcs\" {}\n";
        std::fs::write(&f.recipe, vcs_manifest)?;
        crate::publish(&f.repo, &f.proto, &f.recipe, &f.private)?;
        let vcs_cdx = export_repo_sbom(
            &f.repo,
            "canopa",
            &f.trust,
            None,
            None,
            &[],
            SbomFormat::CycloneDx,
            false,
        )?;
        let vcs_comp = vcs_cdx["components"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "apps/vcs")
            .unwrap();
        assert!(
            vcs_comp["externalReferences"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["type"] == "vcs" && r["url"] == "https://github.com/example/vcs")
        );
        let vcs_spdx = export_repo_sbom(
            &f.repo,
            "canopa",
            &f.trust,
            None,
            None,
            &[],
            SbomFormat::Spdx,
            false,
        )?;
        let vcs_pkg = vcs_spdx["packages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == "apps/vcs")
            .unwrap();
        assert!(
            vcs_pkg["externalRefs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| {
                    r["referenceCategory"] == "OTHER"
                        && r["referenceType"] == "vcs"
                        && r["referenceLocator"] == "https://github.com/example/vcs"
                })
        );
        Ok(())
    }
}
