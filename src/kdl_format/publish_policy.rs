use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use kdl::{KdlDocument, KdlNode};

use crate::{
    attestation::MAX_BUILDERS,
    model::{
        PackageSpec, Version, validate_digest, validate_name, validate_path, validate_publisher,
    },
    repo::{
        AdvisorySeverity, AdvisoryStatus, validate_advisory_cve, validate_advisory_cvss,
        validate_advisory_id, validate_advisory_justification, validate_advisory_timestamp,
    },
};

use super::{Fields, PublisherConfig, document, one, publisher_config, schema};

pub(crate) struct PublishPolicy {
    pub publisher: String,
    pub builder_keys: BTreeSet<String>,
    pub minimum_builders: usize,
    pub recipes: BTreeMap<String, RecipeApproval>,
    pub verify_toolchains: bool,
    pub archive_build_inputs: bool,
    pub require_source_archives: bool,
    pub require_reproducible: bool,
    pub profiles: BTreeMap<String, Profile>,
}

pub(crate) struct RecipeApproval {
    pub sha256: String,
    pub toolchain_config: Option<PathBuf>,
}

pub(crate) struct Profile {
    pub arch: String,
    pub facets: BTreeMap<String, bool>,
    pub variants: BTreeMap<String, String>,
    /// Facet patterns that images may override for profile-protected packages.
    pub facet_overrides: BTreeSet<String>,
    pub packages: BTreeMap<String, Option<Version>>,
    pub upgrade_from: Option<String>,
    pub signed_baselines: Vec<String>,
    pub companions: Vec<Companion>,
    pub elf_library_dirs: Vec<String>,
    pub elf_require_declarations: bool,
    pub rollout_percentage: Option<u8>,
    pub advisories: Vec<ProfileAdvisory>,
}

pub(crate) struct ProfileAdvisory {
    pub id: String,
    pub package: String,
    pub status: AdvisoryStatus,
    pub affected: String,
    pub summary: String,
    pub action: Option<String>,
    pub cves: Vec<String>,
    pub severity: Option<AdvisorySeverity>,
    pub cvss: Option<String>,
    pub justification: Option<String>,
    pub published: Option<String>,
}

pub(crate) fn validate_elf_dirs(arch: &str, dirs: &[String]) -> Result<()> {
    ensure!(
        matches!(arch, "x86_64" | "aarch64"),
        "unsupported architecture for ELF checking {arch}"
    );
    ensure!(
        (1..=32).contains(&dirs.len()),
        "elf-check requires 1 to 32 library-dir entries"
    );
    let mut seen = BTreeSet::new();
    for dir in dirs {
        let relative = dir
            .strip_prefix('/')
            .context("library-dir must be absolute")?;
        validate_path(relative)?;
        ensure!(seen.insert(dir), "duplicate ELF library directory {dir}");
    }
    Ok(())
}

pub(crate) struct Companion {
    pub config: PublisherConfig,
    pub catalog: String,
    pub upgrade_from: Option<String>,
}

fn profile(node: &KdlNode, publisher: &str, parent: &Path) -> Result<(String, Profile)> {
    let fields = Fields::read(
        node,
        1,
        &["architecture", "upgrade-from-sha256", "rollout-percentage"],
        true,
    )?;
    let name = fields.string_arg(0)?;
    validate_name(&name)?;
    let arch = fields.required_string("architecture")?;
    validate_publisher(&arch).context("invalid profile architecture")?;
    let upgrade_from = fields.string("upgrade-from-sha256")?;
    if let Some(hash) = &upgrade_from {
        validate_digest(hash).context("invalid profile upgrade catalog digest")?;
    }
    let rollout_percentage: Option<u8> = fields.integer("rollout-percentage")?;
    ensure!(
        rollout_percentage.is_none_or(|percentage| percentage <= 100),
        "rollout-percentage must be between 0 and 100"
    );
    let mut packages = BTreeMap::new();
    let mut facets = BTreeMap::new();
    let mut variants = BTreeMap::new();
    let mut facet_overrides = BTreeSet::new();
    let mut companions = Vec::new();
    let mut elf_library_dirs = Vec::new();
    let mut elf_require_declarations = false;
    let mut signed_baselines = Vec::new();
    let mut advisories = BTreeMap::new();
    let mut baselines = upgrade_from.iter().cloned().collect::<BTreeSet<_>>();
    let mut names = BTreeSet::from([publisher.to_owned()]);
    for child in node.children().into_iter().flat_map(KdlDocument::nodes) {
        match child.name().value() {
            "advisory" => {
                let fields = Fields::read(
                    child,
                    1,
                    &[
                        "package",
                        "affected",
                        "summary",
                        "action",
                        "status",
                        "cve",
                        "severity",
                        "cvss",
                        "justification",
                        "published",
                    ],
                    false,
                )?;
                let id = fields.string_arg(0)?;
                validate_advisory_id(&id)?;
                let package = fields.required_string("package")?;
                validate_name(&package)?;
                let status = match fields.string("status")? {
                    Some(raw) => AdvisoryStatus::parse_kdl(&raw)?,
                    None => AdvisoryStatus::Fixed,
                };
                let affected = match fields.string("affected")? {
                    Some(range) => range,
                    None if status == AdvisoryStatus::Fixed => {
                        bail!("advisory {id} missing required affected property")
                    }
                    None => "*".to_owned(),
                };
                crate::model::validate_summary(&affected).context("invalid advisory range")?;
                if status == AdvisoryStatus::Fixed || affected != "*" {
                    crate::model::VersionConstraint::parse(Some(&affected))?;
                }
                let summary = fields.required_string("summary")?;
                crate::model::validate_summary(&summary).context("invalid advisory summary")?;
                let action = fields.string("action")?;
                if let Some(action) = &action {
                    crate::model::validate_summary(action)
                        .context("invalid advisory operator action")?;
                }
                let mut cves = Vec::new();
                if let Some(raw_cves) = fields.string("cve")? {
                    let mut seen = BTreeSet::new();
                    for part in raw_cves.split(',') {
                        let cve = part.trim();
                        validate_advisory_cve(cve)
                            .with_context(|| format!("invalid advisory CVE/alias {cve:?}"))?;
                        ensure!(
                            seen.insert(cve.to_owned()),
                            "duplicate CVE/alias {cve:?} on advisory {id}"
                        );
                        cves.push(cve.to_owned());
                    }
                    ensure!(
                        cves.len() <= 32,
                        "advisory {id} lists more than 32 CVE/alias IDs"
                    );
                }
                let severity = fields
                    .string("severity")?
                    .map(|raw| AdvisorySeverity::parse_kdl(&raw))
                    .transpose()?;
                let cvss = fields.string("cvss")?;
                if let Some(cvss) = &cvss {
                    validate_advisory_cvss(cvss)?;
                }
                let justification = fields.string("justification")?;
                if let Some(justification) = &justification {
                    ensure!(
                        status == AdvisoryStatus::NotAffected,
                        "advisory {id} justification requires status=\"not_affected\""
                    );
                    validate_advisory_justification(justification)?;
                }
                let published = fields.string("published")?;
                if let Some(published) = &published {
                    validate_advisory_timestamp(published)?;
                }
                ensure!(
                    advisories
                        .insert(
                            (id.clone(), package.clone()),
                            ProfileAdvisory {
                                id,
                                package,
                                status,
                                affected,
                                summary,
                                action,
                                cves,
                                severity,
                                cvss,
                                justification,
                                published,
                            }
                        )
                        .is_none(),
                    "duplicate advisory for the same package"
                );
            }
            "upgrade-from" => {
                let hash = Fields::read(child, 1, &[], false)?.string_arg(0)?;
                validate_digest(&hash).context("invalid profile upgrade catalog digest")?;
                ensure!(
                    baselines.insert(hash.clone()),
                    "duplicate upgrade baseline {hash}"
                );
                signed_baselines.push(hash);
            }
            "publisher" => {
                let fields =
                    Fields::read(child, 1, &["catalog-sha256", "upgrade-from-sha256"], true)?;
                let name = fields.string_arg(0)?;
                ensure!(
                    names.insert(name.clone()),
                    "duplicate profile publisher {name}"
                );
                let catalog = fields.required_string("catalog-sha256")?;
                validate_digest(&catalog).context("invalid companion catalog digest")?;
                let baseline = fields.string("upgrade-from-sha256")?;
                if let Some(hash) = &baseline {
                    ensure!(
                        upgrade_from.is_some(),
                        "companion upgrade-from-sha256 requires a profile upgrade-from-sha256"
                    );
                    validate_digest(hash).context("invalid companion upgrade catalog digest")?;
                }
                companions.push(Companion {
                    config: publisher_config(child, name, parent)?,
                    catalog,
                    upgrade_from: baseline,
                });
            }
            "package" => {
                let selector = Fields::read(child, 1, &[], false)?.string_arg(0)?;
                let spec = PackageSpec::parse(&selector)?;
                ensure!(
                    spec.publisher.is_none_or(|name| name == publisher),
                    "profile package must belong to {publisher}"
                );
                ensure!(
                    packages
                        .insert(spec.name.to_owned(), spec.version)
                        .is_none(),
                    "duplicate profile package {}",
                    spec.name
                );
            }
            "facet" => {
                let fields = Fields::read(child, 2, &[], false)?;
                let facet = fields.string_arg(0)?;
                crate::model::validate_facet_pattern(&facet).context("invalid profile facet")?;
                let enabled = fields.args[1]
                    .as_bool()
                    .context("facet must be #true or #false")?;
                ensure!(
                    facets.insert(facet.clone(), enabled).is_none(),
                    "duplicate profile facet {facet}"
                );
            }
            "variant" => {
                let fields = Fields::read(child, 2, &[], false)?;
                let variant = fields.string_arg(0)?;
                let value = super::variant_value(fields.args[1])?;
                crate::model::validate_variant(&variant, &value)?;
                ensure!(
                    variant != crate::model::ARCH_VARIANT,
                    "set the architecture variant with the profile architecture"
                );
                ensure!(
                    variants.insert(variant.clone(), value).is_none(),
                    "duplicate profile variant {variant}"
                );
            }
            "allow-facet-override" => {
                let facet = Fields::read(child, 1, &[], false)?.string_arg(0)?;
                crate::model::validate_facet_pattern(&facet)
                    .context("invalid allowed facet override")?;
                ensure!(
                    facet_overrides.insert(facet.clone()),
                    "duplicate allow-facet-override {facet}"
                );
            }
            "elf-check" => {
                ensure!(elf_library_dirs.is_empty(), "duplicate elf-check block");
                let fields = Fields::read(child, 0, &["require-declarations"], true)?;
                elf_require_declarations = fields
                    .properties
                    .get("require-declarations")
                    .map(|value| {
                        value
                            .as_bool()
                            .context("require-declarations must be #true or #false")
                    })
                    .transpose()?
                    .unwrap_or(false);
                let directories = child
                    .children()
                    .context("elf-check requires a library-dir block")?;
                for node in directories.nodes() {
                    ensure!(
                        node.name().value() == "library-dir",
                        "expected library-dir under elf-check"
                    );
                    elf_library_dirs.push(Fields::read(node, 1, &[], false)?.string_arg(0)?);
                }
                validate_elf_dirs(&arch, &elf_library_dirs)?;
            }
            kind => bail!("unknown profile node {kind}"),
        }
    }
    ensure!(
        !packages.is_empty(),
        "profile {name} requires at least one package"
    );
    Ok((
        name,
        Profile {
            arch,
            facets,
            variants,
            facet_overrides,
            packages,
            upgrade_from,
            signed_baselines,
            companions,
            elf_library_dirs,
            elf_require_declarations,
            rollout_percentage,
            advisories: advisories.into_values().collect(),
        },
    ))
}

pub(crate) fn parse(text: &str, parent: &Path) -> Result<PublishPolicy> {
    let doc = document(text)?;
    schema(&doc, super::Kind::PublishPolicy)?;
    ensure!(
        doc.nodes().len() == 2,
        "expected schema-version and publisher nodes"
    );
    let node = one(&doc, "publisher")?;
    let fields = Fields::read(
        node,
        1,
        &[
            "minimum-builders",
            "verify-toolchains",
            "archive-build-inputs",
            "require-source-archives",
            "require-reproducible",
        ],
        true,
    )?;
    let publisher = fields.string_arg(0)?;
    let flag = |name: &str| -> Result<bool> {
        Ok(fields
            .properties
            .get(name)
            .map(|value| {
                value
                    .as_bool()
                    .with_context(|| format!("{name} must be #true or #false"))
            })
            .transpose()?
            .unwrap_or(false))
    };
    let verify_toolchains = flag("verify-toolchains")?;
    let archive_build_inputs = flag("archive-build-inputs")?;
    let require_source_archives = flag("require-source-archives")?;
    let require_reproducible = flag("require-reproducible")?;
    ensure!(
        !require_source_archives || archive_build_inputs,
        "require-source-archives requires archive-build-inputs"
    );
    let minimum_builders = fields.integer("minimum-builders")?.unwrap_or(1);
    ensure!(
        (1..=MAX_BUILDERS).contains(&minimum_builders),
        "minimum-builders must be between 1 and {MAX_BUILDERS}"
    );
    validate_publisher(&publisher)?;
    let mut builder_keys = BTreeSet::new();
    let mut recipes = BTreeMap::new();
    let mut profiles = BTreeMap::new();
    for node in node.children().into_iter().flat_map(KdlDocument::nodes) {
        match node.name().value() {
            "builder-key" => {
                let key = Fields::read(node, 1, &[], false)?.string_arg(0)?;
                ensure!(!key.is_empty(), "empty builder key path");
                ensure!(
                    builder_keys.insert(key.clone()),
                    "duplicate builder key {key}"
                );
            }
            "approve" => {
                let fields =
                    Fields::read(node, 1, &["version", "sha256", "toolchain-config"], false)?;
                let name = fields.string_arg(0)?;
                validate_name(&name)?;
                let version = fields.required_string("version")?;
                let version: Version = version
                    .parse()
                    .with_context(|| format!("invalid approved version {version:?}"))?;
                let digest = fields.required_string("sha256")?;
                validate_digest(&digest).context("invalid approved recipe digest")?;
                let id = format!("cps://{publisher}/{name}@{version}");
                let toolchain_config = fields
                    .string("toolchain-config")?
                    .map(|path| -> Result<PathBuf> {
                        ensure!(
                            !path.is_empty(),
                            "empty toolchain configuration path for {id}"
                        );
                        Ok(parent.join(path))
                    })
                    .transpose()?;
                ensure!(
                    !verify_toolchains || toolchain_config.is_some(),
                    "publish policy requires a toolchain configuration for {id}"
                );
                ensure!(
                    recipes
                        .insert(
                            id.clone(),
                            RecipeApproval {
                                sha256: digest,
                                toolchain_config
                            }
                        )
                        .is_none(),
                    "duplicate approval for {id}"
                );
            }
            "profile" => {
                let (name, profile) = profile(node, &publisher, parent)?;
                ensure!(
                    profiles.insert(name.clone(), profile).is_none(),
                    "duplicate profile {name}"
                );
            }
            name => bail!("unknown publish policy node {name}"),
        }
    }
    ensure!(
        !builder_keys.is_empty(),
        "publish policy requires a builder key"
    );
    Ok(PublishPolicy {
        publisher,
        builder_keys,
        minimum_builders,
        recipes,
        verify_toolchains,
        archive_build_inputs,
        require_source_archives,
        require_reproducible,
        profiles,
    })
}
