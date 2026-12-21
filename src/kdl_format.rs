use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use kdl::{KdlDocument, KdlNode, KdlValue};

use crate::{
    attestation::BuildTrust,
    boot::kernel::Kernel,
    image::accounts,
    model::{
        ARCH_VARIANT, Action, Dependency, DependencyTarget, ImagePolicy, MANIFEST_FORMAT, Manifest,
        NIL_UUID, OptionalDependency, Track, is_uuid, validate_digest, validate_name,
        validate_package_pattern, validate_publisher, validate_variant,
    },
    repo::read_limited,
    systemd::Action as SystemdAction,
    triggers::Trigger,
};

pub(crate) mod build;
pub(crate) mod canonical;
pub(crate) mod mirror_list;
pub(crate) mod publish_policy;
pub(crate) mod publish_release;
pub(crate) mod signer;
pub(crate) mod tree;
pub(crate) mod updates;
pub(crate) mod worker;

/// A kind of KDL document CPS reads, named by its `schema-version` header.
///
/// Each kind has its own schema version, so a change to one format leaves files
/// of every other kind valid.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Kind {
    PackageManifest,
    BuildRecipe,
    GitPackage,
    GitToolchain,
    ToolchainConfig,
    BuildTrust,
    BuildWorker,
    ImageConfig,
    MirrorList,
    PublishPolicy,
    PublishRelease,
    RecipeTree,
    TreeUpdates,
    RecipeUpdates,
    Signer,
}

impl Kind {
    /// The `kind` property of the header.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::PackageManifest => "package-manifest",
            Self::BuildRecipe => "build-recipe",
            Self::GitPackage => "git-package",
            Self::GitToolchain => "git-toolchain",
            Self::ToolchainConfig => "toolchain-config",
            Self::BuildTrust => "build-trust",
            Self::BuildWorker => "build-worker",
            Self::ImageConfig => "image-config",
            Self::MirrorList => "mirror-list",
            Self::PublishPolicy => "publish-policy",
            Self::PublishRelease => "publish-release",
            Self::RecipeTree => "recipe-tree",
            Self::TreeUpdates => "tree-updates",
            Self::RecipeUpdates => "recipe-updates",
            Self::Signer => "signer",
        }
    }

    /// The only schema version CPS reads and writes for this kind.
    pub(crate) const fn version(self) -> u32 {
        match self {
            Self::PackageManifest => MANIFEST_FORMAT,
            Self::BuildRecipe
            | Self::GitPackage
            | Self::GitToolchain
            | Self::ToolchainConfig
            | Self::BuildTrust
            | Self::BuildWorker
            | Self::ImageConfig
            | Self::MirrorList
            | Self::PublishPolicy
            | Self::PublishRelease
            | Self::RecipeTree
            | Self::TreeUpdates
            | Self::RecipeUpdates
            | Self::Signer => 1,
        }
    }
}

/// Action properties named `variant.NAME` select by variant.
const VARIANT_PREFIX: &str = "variant.";
const VARIANT_PROPERTY: &str = "variant.*";

struct Fields<'a> {
    args: Vec<&'a KdlValue>,
    properties: BTreeMap<&'a str, &'a KdlValue>,
}

impl<'a> Fields<'a> {
    fn read(node: &'a KdlNode, count: usize, properties: &[&str], children: bool) -> Result<Self> {
        let name = node.name().value();
        ensure!(
            node.ty().is_none(),
            "type annotations are unsupported on {name}"
        );
        ensure!(
            children || node.children().is_none(),
            "{name} does not take a child block"
        );
        let mut fields = Self {
            args: Vec::new(),
            properties: BTreeMap::new(),
        };
        for entry in node.entries() {
            ensure!(
                entry.ty().is_none(),
                "type annotations are unsupported on {name} values"
            );
            if let Some(key) = entry.name().map(|key| key.value()) {
                ensure!(
                    properties.contains(&key)
                        || (key.starts_with(VARIANT_PREFIX)
                            && properties.contains(&VARIANT_PROPERTY)),
                    "unknown {name} property {key}"
                );
                ensure!(
                    fields.properties.insert(key, entry.value()).is_none(),
                    "duplicate {name} property {key}"
                );
            } else {
                fields.args.push(entry.value());
            }
        }
        ensure!(
            fields.args.len() == count,
            "{name} expects {count} positional arguments"
        );
        Ok(fields)
    }

    fn string_arg(&self, index: usize) -> Result<String> {
        self.args[index]
            .as_string()
            .map(str::to_owned)
            .context("expected a string argument")
    }

    fn string(&self, key: &str) -> Result<Option<String>> {
        self.properties
            .get(key)
            .map(|value| {
                value
                    .as_string()
                    .map(str::to_owned)
                    .with_context(|| format!("{key} must be a string"))
            })
            .transpose()
    }

    fn required_string(&self, key: &str) -> Result<String> {
        self.string(key)?
            .with_context(|| format!("missing {key} property"))
    }

    fn integer<T: TryFrom<i128>>(&self, key: &str) -> Result<Option<T>> {
        self.properties
            .get(key)
            .map(|value| {
                value
                    .as_integer()
                    .and_then(|value| T::try_from(value).ok())
                    .with_context(|| format!("{key} must be an unsigned integer in range"))
            })
            .transpose()
    }

    /// Read `architecture=` and `variant.NAME=` selectors. Values are strings, and `#true` or
    /// `#false` stand for "true" or "false".
    fn variants(&self) -> Result<BTreeMap<String, String>> {
        let mut variants = BTreeMap::new();
        for (&key, value) in &self.properties {
            let name = if key == "architecture" {
                ARCH_VARIANT
            } else if let Some(name) = key.strip_prefix(VARIANT_PREFIX) {
                name
            } else {
                continue;
            };
            let value = variant_value(value).with_context(|| format!("invalid {key}"))?;
            ensure!(
                variants.insert(name.to_owned(), value).is_none(),
                "architecture and variant.architecture select the same variant"
            );
        }
        Ok(variants)
    }

    /// An owner or group name, `root` unless the node names another.
    fn account(&self, key: &str) -> Result<String> {
        Ok(self
            .string(key)?
            .unwrap_or_else(|| accounts::ROOT.to_owned()))
    }
}

/// Whether a facet rule key carries more package scopes than its node declares.
fn name_has_scope(key: &str, package: bool) -> bool {
    key.matches(':').count() > usize::from(package)
}

fn variant_value(value: &KdlValue) -> Result<String> {
    if let Some(value) = value.as_bool() {
        return Ok(value.to_string());
    }
    value
        .as_string()
        .map(str::to_owned)
        .context("variant values must be strings, #true, or #false")
}

fn schema(doc: &KdlDocument, kind: Kind) -> Result<()> {
    let fields = Fields::read(one(doc, "schema-version")?, 1, &["kind"], false)?;
    let (name, version) = (kind.name(), kind.version());
    ensure!(
        fields.required_string("kind")? == name,
        "expected schema-version kind={name:?}"
    );
    ensure!(
        fields.args[0].as_integer() == Some(i128::from(version)),
        "expected schema-version {version} for {name}"
    );
    Ok(())
}

fn one<'a>(doc: &'a KdlDocument, name: &str) -> Result<&'a KdlNode> {
    let mut nodes = doc
        .nodes()
        .iter()
        .filter(|node| node.name().value() == name);
    let node = nodes
        .next()
        .with_context(|| format!("missing {name} node"))?;
    ensure!(nodes.next().is_none(), "duplicate {name} node");
    Ok(node)
}

/// Parse KDL 2.0 only, whatever features other crates enable on `kdl`.
pub(crate) fn document(text: &str) -> Result<KdlDocument> {
    KdlDocument::parse_v2(text).map_err(|error| anyhow::anyhow!("invalid KDL: {error:?}"))
}

pub(crate) fn parse_manifest(text: &str) -> Result<Manifest> {
    parse_package(text, |_| Ok(false), None).map(|(manifest, _)| manifest)
}

/// Parse a package manifest document. `extra` may consume package child nodes
/// that only build templates accept. With a `default_version`, the package may
/// omit `version`, and the result reports whether it declared one.
pub(crate) fn parse_package(
    text: &str,
    mut extra: impl FnMut(&KdlNode) -> Result<bool>,
    default_version: Option<&crate::model::Version>,
) -> Result<(Manifest, bool)> {
    let doc = document(text)?;
    schema(&doc, Kind::PackageManifest)?;
    let package = one(&doc, "package")?;
    ensure!(
        doc.nodes().len() == 2,
        "expected only schema-version and package nodes"
    );
    let fields = Fields::read(
        package,
        1,
        &[
            "publisher",
            "version",
            "upstream-version",
            "architecture",
            "requires-reboot",
            "summary",
            "license",
            "homepage",
            "source-url",
            "source-repo",
        ],
        true,
    )?;
    let declared = fields.properties.contains_key("version");
    let version = match (fields.string("version")?, default_version) {
        (Some(version), _) => version
            .parse()
            .with_context(|| format!("invalid package version {version:?}"))?,
        (None, Some(version)) => version.clone(),
        (None, None) => bail!("missing version property"),
    };
    let mut manifest = Manifest {
        format: MANIFEST_FORMAT,
        name: fields.string_arg(0)?,
        publisher: fields.required_string("publisher")?,
        version,
        upstream_version: fields.string("upstream-version")?,
        architecture: fields.string("architecture")?,
        summary: fields.string("summary")?,
        license: fields.string("license")?,
        homepage: fields.string("homepage")?,
        source_url: fields.string("source-url")?,
        source_repo: fields.string("source-repo")?,
        dependency: Vec::new(),
        provides: BTreeMap::new(),
        optional_dependencies: Vec::new(),
        action: Vec::new(),
        mediated_links: BTreeMap::new(),
        systemd: Vec::new(),
        triggers: Vec::new(),
        kernel: None,
        requires_reboot: fields
            .properties
            .get("requires-reboot")
            .map(|value| {
                value
                    .as_bool()
                    .context("requires-reboot must be #true or #false")
            })
            .transpose()?
            .unwrap_or(false),
    };
    for node in package.children().into_iter().flat_map(KdlDocument::nodes) {
        let name = node.name().value();
        match name {
            "require" | "require-capability" | "recommends" | "incorporate" | "exclude"
            | "require-any" | "conditional" => manifest
                .dependency
                .push(parse_dependency(node).with_context(|| format!("{name} dependency"))?),
            "provides" => {
                let fields = Fields::read(node, 1, &["version"], false)?;
                let name = fields.string_arg(0)?;
                let version = fields
                    .string("version")?
                    .map(|version| version.parse())
                    .transpose()?;
                ensure!(
                    manifest.provides.insert(name.clone(), version).is_none(),
                    "duplicate provided capability {name}"
                );
            }
            "optional" => {
                reject_selectors(node)?;
                let fields = Fields::read(node, 1, &["version", "description"], false)?;
                manifest.optional_dependencies.push(OptionalDependency {
                    target: DependencyTarget {
                        package: fields.string_arg(0)?,
                        version: fields.string("version")?,
                    },
                    description: fields.required_string("description")?,
                });
            }
            "file" | "dir" | "symlink" | "hardlink" => manifest
                .action
                .push(parse_action(node).with_context(|| format!("{name} action"))?),
            "mediate" => {
                let fields = Fields::read(node, 1, &["group", "priority"], false)?;
                let path = fields.string_arg(0)?;
                let group = fields.required_string("group")?;
                let priority = fields.integer("priority")?.unwrap_or(0);
                ensure!(
                    manifest
                        .mediated_links
                        .insert(path.clone(), crate::model::MediatedLink { group, priority })
                        .is_none(),
                    "duplicate mediation for {path}"
                );
            }
            "sysusers" | "tmpfiles" | "preset" => {
                let value = Fields::read(node, 1, &[], false)?.string_arg(0)?;
                let action = match name {
                    "sysusers" => SystemdAction::Sysusers(value),
                    "tmpfiles" => SystemdAction::Tmpfiles(value),
                    _ => SystemdAction::Preset(value),
                };
                manifest.systemd.push(action);
            }
            "trigger" => manifest
                .triggers
                .push(parse_trigger(node).with_context(|| format!("{name} declaration"))?),
            "kernel-install" => {
                ensure!(manifest.kernel.is_none(), "duplicate kernel-install node");
                let fields = Fields::read(node, 1, &["initrd"], false)?;
                let initrd = fields
                    .properties
                    .get("initrd")
                    .map(|value| value.as_bool().context("initrd must be #true or #false"))
                    .transpose()?
                    .unwrap_or(false);
                manifest.kernel = Some(Kernel {
                    release: fields.string_arg(0)?,
                    initrd,
                });
            }
            _ => ensure!(extra(node)?, "unknown package node {name}"),
        }
    }
    Ok((manifest, declared))
}

fn parse_trigger(node: &KdlNode) -> Result<Trigger> {
    let nodes =
        std::iter::once(node).chain(node.children().into_iter().flat_map(KdlDocument::nodes));
    for node in nodes {
        for key in node.entries().iter().filter_map(|entry| entry.name()) {
            let key = key.value();
            ensure!(
                !matches!(key, "facet" | "architecture") && !key.starts_with(VARIANT_PREFIX),
                "triggers cannot carry {key} selectors: a trigger follows the selection of its handler file"
            );
        }
    }
    let fields = Fields::read(node, 1, &["timeout"], true)?;
    let mut trigger = Trigger {
        name: fields.string_arg(0)?,
        handler: None,
        args: Vec::new(),
        watch: Vec::new(),
        outputs: Vec::new(),
        reload: Vec::new(),
        restart: Vec::new(),
        timeout: fields.integer("timeout")?,
    };
    for child in node.children().into_iter().flat_map(KdlDocument::nodes) {
        let name = child.name().value();
        if name == "run" {
            ensure!(trigger.handler.is_none(), "duplicate run node");
            ensure!(
                child.ty().is_none() && child.children().is_none(),
                "run takes only positional arguments"
            );
            let mut values = Vec::new();
            for entry in child.entries() {
                ensure!(
                    entry.ty().is_none() && entry.name().is_none(),
                    "run takes only positional arguments"
                );
                values.push(
                    entry
                        .value()
                        .as_string()
                        .context("run arguments must be strings")?
                        .to_owned(),
                );
            }
            let mut values = values.into_iter();
            trigger.handler = Some(values.next().context("run needs a handler path")?);
            trigger.args = values.collect();
            continue;
        }
        let values = match name {
            "watch" => &mut trigger.watch,
            "output" => &mut trigger.outputs,
            "reload" => &mut trigger.reload,
            "restart" => &mut trigger.restart,
            _ => bail!("unknown trigger node {name}"),
        };
        values.push(Fields::read(child, 1, &[], false)?.string_arg(0)?);
    }
    Ok(trigger)
}

fn parse_target(node: &KdlNode) -> Result<DependencyTarget> {
    let fields = Fields::read(node, 1, &["version"], false)?;
    Ok(DependencyTarget {
        package: fields.string_arg(0)?,
        version: fields.string("version")?,
    })
}

/// Refuse facet and variant selectors on dependencies with an explanation.
fn reject_selectors(node: &KdlNode) -> Result<()> {
    let nodes =
        std::iter::once(node).chain(node.children().into_iter().flat_map(KdlDocument::nodes));
    for node in nodes {
        for key in node.entries().iter().filter_map(|entry| entry.name()) {
            let key = key.value();
            ensure!(
                !matches!(key, "facet" | "architecture") && !key.starts_with(VARIANT_PREFIX),
                "dependencies cannot carry {key} selectors: facets and variants select files within installed packages and never change which packages are installed"
            );
        }
    }
    Ok(())
}

fn parse_dependency(node: &KdlNode) -> Result<Dependency> {
    reject_selectors(node)?;
    let dependency = match node.name().value() {
        "require" => Dependency::Require(parse_target(node)?),
        "require-capability" => Dependency::RequireCapability(parse_target(node)?),
        "recommends" => Dependency::Recommend(parse_target(node)?),
        "incorporate" => Dependency::Incorporate(parse_target(node)?),
        "exclude" => Dependency::Exclude(parse_target(node)?),
        "require-any" => {
            Fields::read(node, 0, &[], true)?;
            let alternatives = node
                .children()
                .context("require-any needs a child block")?
                .nodes()
                .iter()
                .map(|child| {
                    ensure!(
                        child.name().value() == "package",
                        "expected a package alternative"
                    );
                    parse_target(child)
                })
                .collect::<Result<_>>()?;
            Dependency::RequireAny { alternatives }
        }
        "conditional" => {
            let fields = Fields::read(node, 1, &["version", "when", "when-version"], false)?;
            Dependency::Conditional {
                target: DependencyTarget {
                    package: fields.string_arg(0)?,
                    version: fields.string("version")?,
                },
                predicate: DependencyTarget {
                    package: fields.required_string("when")?,
                    version: fields.string("when-version")?,
                },
            }
        }
        name => bail!("unknown dependency {name}"),
    };
    Ok(dependency)
}

fn parse_action(node: &KdlNode) -> Result<Action> {
    let name = node.name().value();
    let props: &[&str] = match name {
        "file" => &[
            "mode",
            "owner",
            "group",
            "architecture",
            "facet",
            VARIANT_PROPERTY,
            "preserve",
            "original-name",
            "sha256",
            "size",
            "capabilities",
        ],
        "dir" => &[
            "mode",
            "owner",
            "group",
            "architecture",
            "facet",
            VARIANT_PROPERTY,
        ],
        "hardlink" => &["target", "architecture", "facet", VARIANT_PROPERTY],
        _ => &[
            "target",
            "owner",
            "group",
            "architecture",
            "facet",
            VARIANT_PROPERTY,
        ],
    };
    let fields = Fields::read(node, 1, props, false)?;
    let path = fields.string_arg(0)?;
    let variants = fields.variants()?;
    let facet = fields.string("facet")?;
    if name == "hardlink" {
        return Ok(Action::Hardlink {
            path,
            target: fields.required_string("target")?,
            variants,
            facet,
        });
    }
    let owner = fields.account("owner")?;
    let group = fields.account("group")?;
    Ok(match name {
        "file" => Action::File {
            path,
            owner,
            group,
            variants,
            facet,
            mode: fields.required_string("mode")?,
            preserve: fields
                .properties
                .get("preserve")
                .map(|value| value.as_bool().context("preserve must be #true or #false"))
                .transpose()?
                .unwrap_or(false),
            original_name: fields.string("original-name")?,
            sha256: fields.string("sha256")?,
            size: fields.integer("size")?,
            capabilities: fields
                .string("capabilities")?
                .as_deref()
                .map(crate::file_caps::FileCapabilities::parse)
                .transpose()?,
        },
        "dir" => Action::Dir {
            path,
            owner,
            group,
            variants,
            facet,
            mode: fields.required_string("mode")?,
        },
        _ => Action::Symlink {
            path,
            owner,
            group,
            variants,
            facet,
            target: fields.required_string("target")?,
        },
    })
}

fn target_node(name: &str, target: &DependencyTarget) -> KdlNode {
    let mut node = KdlNode::new(name);
    node.push(target.package.as_str());
    if let Some(version) = &target.version {
        node.insert("version", version.as_str());
    }
    node
}

fn schema_header(version: u32, kind: &str) -> KdlNode {
    let mut schema = KdlNode::new("schema-version");
    schema.push(i128::from(version));
    schema.insert("kind", kind);
    schema
}

/// The canonical KDL text of a manifest, whose bytes are signed and digested.
/// Fuzz entry point: whatever parses as a package manifest writes back to
/// text that parses the same. Returns whether `data` parsed.
#[cfg(any(fuzzing, test))]
pub(crate) fn fuzz_manifest(data: &[u8]) -> bool {
    let Some(manifest) = str::from_utf8(data)
        .ok()
        .and_then(|text| parse_manifest(text).ok())
    else {
        return false;
    };
    let _ = manifest.validate(false);
    let written = manifest_text(&manifest);
    assert_eq!(parse_manifest(&written).ok().as_ref(), Some(&manifest));
    true
}

pub(crate) fn manifest_text(manifest: &Manifest) -> String {
    let mut doc = KdlDocument::new();
    doc.nodes_mut()
        .push(schema_header(manifest.format, Kind::PackageManifest.name()));
    let mut package = KdlNode::new("package");
    package.push(manifest.name.as_str());
    package.insert("publisher", manifest.publisher.as_str());
    package.insert("version", manifest.version.to_string());
    if let Some(version) = &manifest.upstream_version {
        package.insert("upstream-version", version.as_str());
    }
    if let Some(architecture) = &manifest.architecture {
        package.insert("architecture", architecture.as_str());
    }
    if manifest.requires_reboot {
        package.insert("requires-reboot", true);
    }
    if let Some(summary) = &manifest.summary {
        package.insert("summary", summary.as_str());
    }
    for (key, value) in [
        ("license", &manifest.license),
        ("homepage", &manifest.homepage),
        ("source-url", &manifest.source_url),
        ("source-repo", &manifest.source_repo),
    ] {
        if let Some(value) = value {
            package.insert(key, value.as_str());
        }
    }
    let children = package.ensure_children().nodes_mut();
    for dependency in &manifest.dependency {
        children.push(match dependency {
            Dependency::Require(target) => target_node("require", target),
            Dependency::RequireCapability(target) => target_node("require-capability", target),
            Dependency::Recommend(target) => target_node("recommends", target),
            Dependency::Incorporate(target) => target_node("incorporate", target),
            Dependency::Exclude(target) => target_node("exclude", target),
            Dependency::RequireAny { alternatives } => {
                let mut node = KdlNode::new("require-any");
                node.ensure_children().nodes_mut().extend(
                    alternatives
                        .iter()
                        .map(|target| target_node("package", target)),
                );
                node
            }
            Dependency::Conditional { target, predicate } => {
                let mut node = target_node("conditional", target);
                node.insert("when", predicate.package.as_str());
                if let Some(version) = &predicate.version {
                    node.insert("when-version", version.as_str());
                }
                node
            }
        });
    }
    for (name, version) in &manifest.provides {
        let mut node = KdlNode::new("provides");
        node.push(name.as_str());
        if let Some(version) = version {
            node.insert("version", version.to_string());
        }
        children.push(node);
    }
    for optional in &manifest.optional_dependencies {
        let mut node = target_node("optional", &optional.target);
        node.insert("description", optional.description.as_str());
        children.push(node);
    }
    for (path, link) in &manifest.mediated_links {
        let mut node = KdlNode::new("mediate");
        node.push(path.as_str());
        node.insert("group", link.group.as_str());
        if link.priority != 0 {
            node.insert("priority", i128::from(link.priority));
        }
        children.push(node);
    }
    for action in &manifest.action {
        let mut node = KdlNode::new(match action {
            Action::File { .. } => "file",
            Action::Dir { .. } => "dir",
            Action::Symlink { .. } => "symlink",
            Action::Hardlink { .. } => "hardlink",
        });
        node.push(action.path());
        let owner = match action {
            Action::File {
                owner,
                group,
                mode,
                preserve,
                original_name,
                sha256,
                size,
                capabilities,
                ..
            } => {
                node.insert("mode", mode.as_str());
                if *preserve {
                    node.insert("preserve", true);
                }
                if let Some(original_name) = original_name {
                    node.insert("original-name", original_name.as_str());
                }
                if let Some(sha256) = sha256 {
                    node.insert("sha256", sha256.as_str());
                }
                if let Some(size) = size {
                    node.insert("size", i128::from(*size));
                }
                if let Some(capabilities) = capabilities {
                    node.insert("capabilities", capabilities.to_string());
                }
                Some((owner, group))
            }
            Action::Dir {
                owner, group, mode, ..
            } => {
                node.insert("mode", mode.as_str());
                Some((owner, group))
            }
            Action::Symlink {
                owner,
                group,
                target,
                ..
            } => {
                node.insert("target", target.as_str());
                Some((owner, group))
            }
            Action::Hardlink { target, .. } => {
                node.insert("target", target.as_str());
                None
            }
        };
        // Most files belong to root, so only other accounts are written.
        if let Some((owner, group)) = owner {
            if owner != accounts::ROOT {
                node.insert("owner", owner.as_str());
            }
            if group != accounts::ROOT {
                node.insert("group", group.as_str());
            }
        }
        let selectors = action.selectors();
        if let Some(facet) = selectors.facet {
            node.insert("facet", facet);
        }
        for (name, value) in selectors.variants {
            if name == ARCH_VARIANT {
                node.insert("architecture", value.as_str());
            } else {
                node.insert(format!("{VARIANT_PREFIX}{name}").as_str(), value.as_str());
            }
        }
        children.push(node);
    }
    for effect in &manifest.systemd {
        let mut node = KdlNode::new(effect.kind());
        node.push(effect.name());
        children.push(node);
    }
    for trigger in &manifest.triggers {
        let mut node = KdlNode::new("trigger");
        node.push(trigger.name.as_str());
        if let Some(timeout) = trigger.timeout {
            node.insert("timeout", i128::from(timeout));
        }
        let mut block = KdlDocument::new();
        if let Some(handler) = &trigger.handler {
            let mut run = KdlNode::new("run");
            run.push(handler.as_str());
            for arg in &trigger.args {
                run.push(arg.as_str());
            }
            block.nodes_mut().push(run);
        }
        for (kind, values) in [
            ("watch", &trigger.watch),
            ("output", &trigger.outputs),
            ("reload", &trigger.reload),
            ("restart", &trigger.restart),
        ] {
            for value in values {
                let mut child = KdlNode::new(kind);
                child.push(value.as_str());
                block.nodes_mut().push(child);
            }
        }
        node.set_children(block);
        children.push(node);
    }
    if let Some(kernel) = &manifest.kernel {
        let mut node = KdlNode::new("kernel-install");
        node.push(kernel.release.as_str());
        if kernel.initrd {
            node.insert("initrd", true);
        }
        children.push(node);
    }
    doc.nodes_mut().push(package);
    canonical::write(&doc).expect("manifests hold only strings, integers, and booleans")
}

pub(crate) struct PublisherConfig {
    pub name: String,
    pub repository: PathBuf,
    pub trust_key: PathBuf,
    pub track: Track,
    pub build_trust: Option<BuildTrustConfig>,
}

pub(crate) struct BuildTrustConfig {
    minimum_builders: usize,
    require_reproducible: bool,
    keys: Vec<PathBuf>,
}

impl BuildTrustConfig {
    pub(crate) fn load(&self, publisher_key: &[u8]) -> Result<BuildTrust> {
        let trust = BuildTrust::load(self.minimum_builders, &self.keys)?
            .with_require_reproducible(self.require_reproducible);
        trust.check_publisher_trust(publisher_key)?;
        Ok(trust)
    }
}

pub(crate) fn read_build_trust(path: &Path) -> Result<BuildTrustConfig> {
    let path = fs::canonicalize(path)
        .with_context(|| format!("opening build trust policy {}", path.display()))?;
    let parent = path
        .parent()
        .context("missing build trust policy directory")?;
    let bytes = read_limited(File::open(&path)?, 1024 * 1024)?;
    let doc = document(std::str::from_utf8(&bytes)?)?;
    schema(&doc, Kind::BuildTrust)?;
    ensure!(
        doc.nodes().len() == 2,
        "expected only schema-version and build-trust"
    );
    build_trust_config(one(&doc, "build-trust")?, parent)
        .with_context(|| format!("parsing build trust policy {}", path.display()))
}

fn build_trust_config(node: &KdlNode, parent: &Path) -> Result<BuildTrustConfig> {
    let fields = Fields::read(node, 0, &["minimum-builders", "require-reproducible"], true)?;
    let require_reproducible = fields
        .properties
        .get("require-reproducible")
        .map(|value| {
            value
                .as_bool()
                .context("require-reproducible must be #true or #false")
        })
        .transpose()?
        .unwrap_or(false);
    let keys = node
        .children()
        .context("build-trust requires a builder-key block")?
        .nodes()
        .iter()
        .map(|entry| {
            ensure!(
                entry.name().value() == "builder-key",
                "expected builder-key in build-trust"
            );
            Ok(parent.join(Fields::read(entry, 1, &[], false)?.string_arg(0)?))
        })
        .collect::<Result<_>>()?;
    Ok(BuildTrustConfig {
        minimum_builders: fields.integer("minimum-builders")?.unwrap_or(1),
        require_reproducible,
        keys,
    })
}

fn publisher_config(node: &KdlNode, name: String, parent: &Path) -> Result<PublisherConfig> {
    validate_publisher(&name)?;
    let children = node
        .children()
        .context("publisher requires a configuration block")?;
    let repo = Fields::read(one(children, "repository")?, 1, &[], false)?.string_arg(0)?;
    let key = Fields::read(one(children, "trust-root")?, 1, &[], false)?.string_arg(0)?;
    let build_trust = children
        .nodes()
        .iter()
        .find(|entry| entry.name().value() == "build-trust")
        .map(|node| build_trust_config(node, parent))
        .transpose()?;
    ensure!(
        children.nodes().len() == 2 + usize::from(build_trust.is_some()),
        "expected repository, trust-root, and optional build-trust under publisher"
    );
    Ok(PublisherConfig {
        name,
        repository: parent.join(repo),
        trust_key: parent.join(key),
        track: Track::default(),
        build_trust,
    })
}

pub(crate) struct ImageDefinition {
    pub publishers: Vec<PublisherConfig>,
    pub arch: String,
    pub policy: ImagePolicy,
    pub release_profile: Option<String>,
    pub bootstrap_catalog: Option<String>,
    pub image_id: Option<String>,
    pub mirrors: BTreeMap<String, MirrorConfig>,
    pub boot_btrfs: Option<BtrfsConfig>,
    pub stage_packages: BTreeSet<String>,
    pub cache_keep_versions: Option<usize>,
    pub git_toolchain_config: Option<PathBuf>,
    /// The pins a Git recipe's `toolchain "default"` stands for.
    pub git_default_toolchain: Option<PathBuf>,
    /// Worker limits for Git package builds.
    pub git_worker_config: Option<PathBuf>,
    pub refresh_policies: BTreeMap<String, crate::repo::release::RefreshPolicy>,
    pub unattended_upgrade: UnattendedUpgradeConfig,
}

/// How `cps upgrade --unattended` handles available updates.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum UnattendedMode {
    /// Plan upgrades and download verified payloads without applying or staging.
    FetchOnly,
    /// Apply live-safe updates immediately without fetching or staging reboot upgrades.
    LiveOnly,
    /// Apply live-safe updates immediately and pre-fetch payloads for any remaining staged upgrade.
    LiveAndFetch,
    /// Apply live-safe updates immediately and auto-stage any remaining reboot-requiring upgrade.
    #[default]
    Stage,
}

/// Whether `cps upgrade --unattended` triggers a reboot or KHO handover for a staged trial.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum UnattendedReboot {
    #[default]
    Never,
    Reboot,
    Handover,
}

/// A daily local-time half-open interval `[start, end)` during which automatic
/// reboots or handovers are permitted. When `start > end`, the window wraps
/// past midnight.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct RebootWindow {
    start_minute: u16,
    end_minute: u16,
}

impl RebootWindow {
    pub(crate) fn parse(value: &str) -> Result<Self> {
        let (start, end) = value
            .split_once('-')
            .with_context(|| format!("invalid reboot-window {value:?}; expected HH:MM-HH:MM"))?;
        let start_minute = parse_hhmm(start)
            .with_context(|| format!("invalid reboot-window start in {value:?}"))?;
        let end_minute =
            parse_hhmm(end).with_context(|| format!("invalid reboot-window end in {value:?}"))?;
        ensure!(
            start_minute != end_minute,
            "reboot-window {value:?} start and end must differ"
        );
        Ok(Self {
            start_minute,
            end_minute,
        })
    }

    pub(crate) fn contains(self, time: jiff::civil::Time) -> bool {
        let minute = u16::from(time.hour() as u8) * 60 + u16::from(time.minute() as u8);
        if self.start_minute < self.end_minute {
            minute >= self.start_minute && minute < self.end_minute
        } else {
            minute >= self.start_minute || minute < self.end_minute
        }
    }
}

impl std::fmt::Display for RebootWindow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{:02}:{:02}-{:02}:{:02}",
            self.start_minute / 60,
            self.start_minute % 60,
            self.end_minute / 60,
            self.end_minute % 60
        )
    }
}

fn parse_hhmm(value: &str) -> Result<u16> {
    let bytes = value.as_bytes();
    ensure!(
        bytes.len() == 5
            && bytes[2] == b':'
            && bytes[0].is_ascii_digit()
            && bytes[1].is_ascii_digit()
            && bytes[3].is_ascii_digit()
            && bytes[4].is_ascii_digit(),
        "expected HH:MM in 24-hour time"
    );
    let hour = u16::from(bytes[0] - b'0') * 10 + u16::from(bytes[1] - b'0');
    let minute = u16::from(bytes[3] - b'0') * 10 + u16::from(bytes[4] - b'0');
    ensure!(hour < 24 && minute < 60, "time {value:?} is out of range");
    Ok(hour * 60 + minute)
}

/// Declarative policy for `cps upgrade --unattended`, configured by the
/// optional `unattended-upgrade` block in `/etc/cps/image.kdl`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct UnattendedUpgradeConfig {
    pub mode: UnattendedMode,
    pub base_only: bool,
    pub advisories_only: bool,
    pub exclude: BTreeSet<String>,
    pub autoremove: bool,
    pub reboot: UnattendedReboot,
    pub reboot_window: Option<RebootWindow>,
    pub reboot_with_users: bool,
    pub only_on_ac_power: bool,
}

fn parse_unattended_upgrade(node: &KdlNode) -> Result<UnattendedUpgradeConfig> {
    Fields::read(node, 0, &[], true)?;
    let mut config = UnattendedUpgradeConfig::default();
    let mut seen = BTreeSet::new();
    for child in node.children().map(|doc| doc.nodes()).unwrap_or_default() {
        let name = child.name().value();
        if name != "exclude" {
            ensure!(
                seen.insert(name),
                "duplicate {name} node in unattended-upgrade"
            );
        }
        let fields = Fields::read(child, 1, &[], false)?;
        let read_bool = || {
            fields.args[0]
                .as_bool()
                .with_context(|| format!("{name} must be #true or #false"))
        };
        match name {
            "mode" => {
                config.mode = match fields.string_arg(0)?.as_str() {
                    "fetch-only" => UnattendedMode::FetchOnly,
                    "live-only" => UnattendedMode::LiveOnly,
                    "live-and-fetch" => UnattendedMode::LiveAndFetch,
                    "stage" => UnattendedMode::Stage,
                    other => bail!(
                        "invalid unattended-upgrade mode {other:?}; expected \"fetch-only\", \
                         \"live-only\", \"live-and-fetch\", or \"stage\""
                    ),
                };
            }
            "base-only" => config.base_only = read_bool()?,
            "advisories-only" => config.advisories_only = read_bool()?,
            "exclude" => {
                let pattern = fields.string_arg(0)?;
                validate_package_pattern(&pattern)?;
                ensure!(
                    config.exclude.insert(pattern.clone()),
                    "duplicate exclude pattern {pattern:?} in unattended-upgrade"
                );
            }
            "autoremove" => config.autoremove = read_bool()?,
            "reboot" => {
                config.reboot = match fields.string_arg(0)?.as_str() {
                    "never" => UnattendedReboot::Never,
                    "reboot" => UnattendedReboot::Reboot,
                    "handover" => UnattendedReboot::Handover,
                    other => bail!(
                        "invalid unattended-upgrade reboot policy {other:?}; expected \"never\", \
                         \"reboot\", or \"handover\""
                    ),
                };
            }
            "reboot-window" => {
                config.reboot_window = Some(RebootWindow::parse(&fields.string_arg(0)?)?);
            }
            "reboot-with-users" => config.reboot_with_users = read_bool()?,
            "only-on-ac-power" => config.only_on_ac_power = read_bool()?,
            _ => bail!("unknown unattended-upgrade child {name}"),
        }
    }
    ensure!(
        config.reboot == UnattendedReboot::Never || config.mode == UnattendedMode::Stage,
        "unattended-upgrade reboot policy other than \"never\" requires mode \"stage\""
    );
    Ok(config)
}

pub(crate) struct BtrfsConfig {
    pub volume: PathBuf,
    pub environments: PathBuf,
    pub esp: PathBuf,
    pub activation: crate::boot::Activation,
    pub uki: bool,
    pub uefi: bool,
    /// Known-good environments retained beyond the protected ones.
    pub keep_environments: usize,
    pub auto_prune: bool,
    /// Snapshot the running root as a known-good environment before each live change.
    pub live_backup: bool,
    /// Nested subvolumes that staged roots replace with empty directories.
    pub exclude_subvolumes: Vec<String>,
}

pub(crate) struct MirrorConfig {
    pub root: PathBuf,
    pub metadata: String,
    pub targets: String,
}

/// The largest image configuration CPS reads.
const IMAGE_DEFINITION_LIMIT: u64 = 1024 * 1024;

pub(crate) fn read_image_definition(path: &Path) -> Result<ImageDefinition> {
    let bytes = fs::File::open(path)
        .map_err(anyhow::Error::from)
        .and_then(|file| crate::repo::read_limited(file, IMAGE_DEFINITION_LIMIT))
        .with_context(|| format!("reading {}", path.display()))?;
    let input = String::from_utf8(bytes).with_context(|| format!("reading {}", path.display()))?;
    let parent = fs::canonicalize(path)?
        .parent()
        .context("missing config directory")?
        .to_owned();
    parse_image_config(&input, &parent).with_context(|| format!("parsing {}", path.display()))
}

fn parse_image_config(text: &str, parent: &Path) -> Result<ImageDefinition> {
    let doc = document(text)?;
    schema(&doc, Kind::ImageConfig)?;
    let mut config = ImageDefinition {
        publishers: Vec::new(),
        arch: std::env::consts::ARCH.to_owned(),
        policy: ImagePolicy::default(),
        release_profile: None,
        bootstrap_catalog: None,
        image_id: None,
        mirrors: BTreeMap::new(),
        boot_btrfs: None,
        stage_packages: BTreeSet::new(),
        cache_keep_versions: None,
        git_toolchain_config: None,
        git_default_toolchain: None,
        git_worker_config: None,
        refresh_policies: BTreeMap::new(),
        unattended_upgrade: UnattendedUpgradeConfig::default(),
    };
    let mut architecture = false;
    let mut has_unattended_upgrade = false;
    let mut names = BTreeSet::new();
    for node in doc.nodes() {
        match node.name().value() {
            "schema-version" => {}
            "publisher" => {
                let fields = Fields::read(node, 1, &["track"], true)?;
                let name = fields.string_arg(0)?;
                ensure!(names.insert(name.clone()), "duplicate publisher {name}");
                let mut publisher = publisher_config(node, name, parent)?;
                if let Some(track) = fields.string("track")? {
                    publisher.track = track.parse()?;
                }
                config.publishers.push(publisher);
            }
            "mirror" => {
                let fields = Fields::read(node, 1, &["root", "metadata", "targets"], false)?;
                let name = fields.string_arg(0)?;
                let mirror = MirrorConfig {
                    root: parent.join(fields.required_string("root")?),
                    metadata: fields.required_string("metadata")?,
                    targets: fields.required_string("targets")?,
                };
                ensure!(
                    config.mirrors.insert(name.clone(), mirror).is_none(),
                    "duplicate mirror for publisher {name}"
                );
            }
            "refresh-policy" => {
                let fields =
                    Fields::read(node, 1, &["on-unavailable", "max-staleness-hours"], false)?;
                let name = fields.string_arg(0)?;
                validate_publisher(&name)?;
                let hours = fields.integer::<u64>("max-staleness-hours")?;
                let policy = match fields.required_string("on-unavailable")?.as_str() {
                    "fail" => {
                        ensure!(
                            hours.is_none(),
                            "max-staleness-hours applies only to on-unavailable=\"defer\""
                        );
                        None
                    }
                    "defer" => Some(
                        hours
                            .filter(|hours| {
                                (1..=crate::repo::release::RefreshPolicy::MAX_STALENESS_HOURS)
                                    .contains(hours)
                            })
                            .context("on-unavailable=\"defer\" needs max-staleness-hours between 1 and 8784")?,
                    ),
                    _ => bail!("on-unavailable must be \"fail\" or \"defer\""),
                };
                let policy = crate::repo::release::RefreshPolicy {
                    defer_unavailable_hours: policy,
                };
                ensure!(
                    config
                        .refresh_policies
                        .insert(name.clone(), policy)
                        .is_none(),
                    "duplicate refresh-policy for publisher {name}"
                );
            }
            "boot-btrfs" => {
                ensure!(config.boot_btrfs.is_none(), "duplicate boot-btrfs node");
                let fields = Fields::read(
                    node,
                    0,
                    &[
                        "volume",
                        "environments",
                        "esp",
                        "root-partuuid",
                        "options",
                        "kernel",
                        "initrd",
                        "uki",
                        "uefi",
                        "tries",
                        "keep-environments",
                        "auto-prune",
                        "live-backup",
                        "pcr-private-key",
                        "pcr-public-key",
                    ],
                    true,
                )?;
                let mut exclude_subvolumes = Vec::new();
                for child in node.children().map(|doc| doc.nodes()).unwrap_or_default() {
                    ensure!(
                        child.name().value() == "exclude-subvolume",
                        "unknown boot-btrfs child {}",
                        child.name().value()
                    );
                    let path = Fields::read(child, 1, &[], false)?.string_arg(0)?;
                    ensure!(
                        !exclude_subvolumes.contains(&path),
                        "duplicate exclude-subvolume {path}"
                    );
                    exclude_subvolumes.push(path);
                }
                crate::boot::excluded_subvolumes(&exclude_subvolumes)?;
                let keep_environments = fields.integer("keep-environments")?.unwrap_or(3);
                ensure!(
                    (1..=99).contains(&keep_environments),
                    "keep-environments must be between 1 and 99"
                );
                let uefi = fields
                    .properties
                    .get("uefi")
                    .map(|value| value.as_bool().context("uefi must be #true or #false"))
                    .transpose()?
                    .unwrap_or(false);
                let tries = fields.integer("tries")?.unwrap_or(if uefi { 1 } else { 2 });
                ensure!(
                    (1..=99).contains(&tries),
                    "boot tries must be between 1 and 99"
                );
                ensure!(
                    !uefi || tries == 1,
                    "direct UEFI trials allow exactly one boot attempt"
                );
                let uki = fields
                    .properties
                    .get("uki")
                    .map(|value| value.as_bool().context("uki must be #true or #false"))
                    .transpose()?
                    .unwrap_or(false);
                let pcr_key = match (
                    fields.string("pcr-private-key")?,
                    fields.string("pcr-public-key")?,
                ) {
                    (None, None) => None,
                    (Some(private), Some(public)) => {
                        ensure!(
                            uki || uefi,
                            "pcr-private-key needs signed UKIs: set uki=#true or uefi=#true"
                        );
                        Some(crate::boot::PcrKey {
                            private: parent.join(private),
                            public: parent.join(public),
                        })
                    }
                    _ => bail!("set pcr-private-key and pcr-public-key together"),
                };
                config.boot_btrfs = Some(BtrfsConfig {
                    volume: parent.join(fields.required_string("volume")?),
                    environments: parent.join(fields.required_string("environments")?),
                    esp: parent.join(fields.required_string("esp")?),
                    uki,
                    uefi,
                    keep_environments,
                    auto_prune: fields
                        .properties
                        .get("auto-prune")
                        .map(|value| {
                            value
                                .as_bool()
                                .context("auto-prune must be #true or #false")
                        })
                        .transpose()?
                        .unwrap_or(true),
                    live_backup: fields
                        .properties
                        .get("live-backup")
                        .map(|value| {
                            value
                                .as_bool()
                                .context("live-backup must be #true or #false")
                        })
                        .transpose()?
                        .unwrap_or(true),
                    exclude_subvolumes,
                    activation: crate::boot::Activation {
                        root_partuuid: fields.string("root-partuuid")?,
                        kernel: fields
                            .string("kernel")?
                            .unwrap_or_else(|| "boot/vmlinuz".into()),
                        initrd: fields.string("initrd")?,
                        options: fields.string("options")?.unwrap_or_default(),
                        tries: tries
                            .try_into()
                            .context("boot tries must be between 1 and 99")?,
                        known_good: false,
                        auto_staged: false,
                        pcr_key,
                    },
                });
            }
            "git-toolchain-config" => {
                ensure!(
                    config.git_toolchain_config.is_none(),
                    "duplicate git-toolchain-config node"
                );
                let fields = Fields::read(node, 1, &["default"], false)?;
                config.git_toolchain_config = Some(parent.join(fields.string_arg(0)?));
                config.git_default_toolchain =
                    fields.string("default")?.map(|path| parent.join(path));
            }
            "git-worker-config" => {
                ensure!(
                    config.git_worker_config.is_none(),
                    "duplicate git-worker-config node"
                );
                let path = Fields::read(node, 1, &[], false)?.string_arg(0)?;
                config.git_worker_config = Some(parent.join(path));
            }
            "keep-cache-versions" => {
                ensure!(
                    config.cache_keep_versions.is_none(),
                    "duplicate keep-cache-versions node"
                );
                let fields = Fields::read(node, 1, &[], false)?;
                let versions = fields.args[0]
                    .as_integer()
                    .and_then(|value| usize::try_from(value).ok())
                    .context("keep-cache-versions must be an unsigned integer in range")?;
                config.cache_keep_versions = Some(versions);
            }
            "stage-package" => {
                let name = Fields::read(node, 1, &[], false)?.string_arg(0)?;
                validate_name(&name)?;
                ensure!(
                    config.stage_packages.insert(name.clone()),
                    "duplicate stage-package {name}"
                );
            }
            "architecture" => {
                ensure!(!architecture, "duplicate architecture node");
                architecture = true;
                config.arch = Fields::read(node, 1, &[], false)?.string_arg(0)?;
            }
            "image-id" => {
                ensure!(config.image_id.is_none(), "duplicate image-id node");
                let id = Fields::read(node, 1, &[], false)?.string_arg(0)?;
                ensure!(
                    is_uuid(&id) && id != NIL_UUID,
                    "image-id must be a nonzero UUID"
                );
                config.image_id = Some(id.to_ascii_lowercase());
            }
            "release-profile" => {
                ensure!(
                    config.release_profile.is_none(),
                    "duplicate release-profile node"
                );
                let fields = Fields::read(node, 1, &["bootstrap-catalog-sha256"], false)?;
                let name = fields.string_arg(0)?;
                validate_name(&name).context("invalid release profile name")?;
                config.release_profile = Some(name);
                config.bootstrap_catalog = fields.string("bootstrap-catalog-sha256")?;
                if let Some(catalog) = &config.bootstrap_catalog {
                    validate_digest(catalog).context("invalid bootstrap catalog")?;
                }
            }
            "facet" => {
                let fields = Fields::read(node, 2, &["package", "with-dependencies"], false)?;
                let name = fields.string_arg(0)?;
                let enabled = fields.args[1]
                    .as_bool()
                    .context("facet must be #true or #false")?;
                let with_dependencies = fields
                    .properties
                    .get("with-dependencies")
                    .map(|value| {
                        value
                            .as_bool()
                            .context("with-dependencies must be #true or #false")
                    })
                    .transpose()?
                    .unwrap_or(false);
                let key = match fields.string("package")? {
                    Some(package) => format!("{package}:{name}"),
                    None if with_dependencies => {
                        bail!("with-dependencies requires a package property")
                    }
                    None => name,
                };
                ensure!(
                    !name_has_scope(&key, fields.properties.contains_key("package")),
                    "write per-package facets as facet NAME VALUE package=PACKAGE"
                );
                config
                    .policy
                    .insert_facet(&key, enabled, with_dependencies)?;
            }
            "unattended-upgrade" => {
                ensure!(!has_unattended_upgrade, "duplicate unattended-upgrade node");
                has_unattended_upgrade = true;
                config.unattended_upgrade = parse_unattended_upgrade(node)?;
            }
            "variant" => {
                let fields = Fields::read(node, 2, &[], false)?;
                let name = fields.string_arg(0)?;
                let value = variant_value(fields.args[1])?;
                validate_variant(&name, &value)?;
                ensure!(
                    name != ARCH_VARIANT,
                    "set the architecture variant with the architecture node"
                );
                ensure!(
                    config.policy.variants.insert(name.clone(), value).is_none(),
                    "duplicate variant {name}"
                );
            }
            name => bail!("unknown image configuration node {name}"),
        }
    }
    ensure!(!config.publishers.is_empty(), "missing publisher node");
    ensure!(
        config.unattended_upgrade.reboot != UnattendedReboot::Handover
            || config
                .boot_btrfs
                .as_ref()
                .is_none_or(|boot| boot.activation.pcr_key.is_none()),
        "a staged kernel handover is not measured and cannot unlock TPM-bound storage; \
         use unattended-upgrade reboot=\"reboot\" with pcr-private-key"
    );
    for publisher in config.mirrors.keys() {
        ensure!(
            names.contains(publisher),
            "mirror has no configured publisher {publisher}"
        );
    }
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configuration_resolves_paths_and_checks_duplicates() -> Result<()> {
        let config = r#"
            schema-version 1 kind="image-config"
            publisher "canopa" {
                repository "../repo"
                trust-root "/etc/keys/canopa.trust.json"
            }
            architecture "aarch64"
            keep-cache-versions 2
            facet "doc.man" #false
            image-id "A47593C2-E985-42D2-92B6-44C7057E1E96"
        "#;
        let parsed = parse_image_config(config, Path::new("/tmp/config"))?;
        for invalid in [
            config.replace(" kind=\"image-config\"", ""),
            config.replace("image-config", "toolchain-config"),
        ] {
            assert!(parse_image_config(&invalid, Path::new("/tmp/config")).is_err());
        }
        assert_eq!(
            parsed.publishers[0].repository,
            Path::new("/tmp/config/../repo")
        );
        assert_eq!(
            parsed.publishers[0].trust_key,
            Path::new("/etc/keys/canopa.trust.json")
        );
        assert_eq!(parsed.arch, "aarch64");
        assert_eq!(parsed.cache_keep_versions, Some(2));
        assert!(!parsed.policy.facets["doc.man"]);
        assert_eq!(
            parsed.image_id.as_deref(),
            Some("a47593c2-e985-42d2-92b6-44c7057e1e96")
        );
        assert!(
            parse_image_config(
                &config.replace("A47593C2-E985-42D2-92B6-44C7057E1E96", NIL_UUID),
                Path::new("/tmp")
            )
            .err()
            .unwrap()
            .to_string()
            .contains("image-id must be a nonzero UUID")
        );
        assert!(
            parse_image_config(
                &format!("{config}\nfacet \"doc.man\" #true\n"),
                Path::new("/tmp")
            )
            .is_err()
        );
        for invalid in ["-1", "#true", "2\nkeep-cache-versions 1"] {
            assert!(
                parse_image_config(
                    &config.replace(
                        "keep-cache-versions 2",
                        &format!("keep-cache-versions {invalid}")
                    ),
                    Path::new("/tmp"),
                )
                .is_err()
            );
        }
        Ok(())
    }

    #[test]
    fn refresh_policies_default_to_failing_and_bound_deferral() -> Result<()> {
        let header = "schema-version 1 kind=\"image-config\"\npublisher \"canopa\" { repository \"repo\"; trust-root \"trust.json\"; }\n";
        let parsed = parse_image_config(
            &format!(
                "{header}refresh-policy \"extras\" on-unavailable=\"defer\" max-staleness-hours=72\nrefresh-policy \"tools\" on-unavailable=\"fail\"\n"
            ),
            Path::new("/tmp"),
        )?;
        assert_eq!(
            parsed.refresh_policies["extras"].defer_unavailable_hours,
            Some(72)
        );
        assert_eq!(
            parsed.refresh_policies["tools"].defer_unavailable_hours,
            None
        );
        for invalid in [
            "refresh-policy \"extras\" on-unavailable=\"defer\"",
            "refresh-policy \"extras\" on-unavailable=\"defer\" max-staleness-hours=0",
            "refresh-policy \"extras\" on-unavailable=\"defer\" max-staleness-hours=9000",
            "refresh-policy \"extras\" on-unavailable=\"fail\" max-staleness-hours=1",
            "refresh-policy \"extras\" on-unavailable=\"warn\"",
            "refresh-policy \"extras\"",
            "refresh-policy \"Bad Name\" on-unavailable=\"fail\"",
            "refresh-policy \"extras\" on-unavailable=\"fail\"\nrefresh-policy \"extras\" on-unavailable=\"fail\"",
        ] {
            assert!(
                parse_image_config(&format!("{header}{invalid}\n"), Path::new("/tmp")).is_err(),
                "accepted {invalid}"
            );
        }
        Ok(())
    }

    #[test]
    fn boot_btrfs_retention_and_subvolume_exclusions() -> Result<()> {
        let base = r#"
            schema-version 1 kind="image-config"
            publisher "canopa" {
                repository "../repo"
                trust-root "/etc/keys/canopa.trust.json"
            }
        "#;
        let node = r#"boot-btrfs volume="/cps" environments="/cps/@environments" esp="/efi""#;
        let parse = |boot: &str| {
            parse_image_config(
                &format!(
                    "{base}{boot}
"
                ),
                Path::new("/tmp"),
            )
        };
        let defaults = parse(node)?.boot_btrfs.context("missing boot-btrfs")?;
        assert_eq!(defaults.keep_environments, 3);
        assert!(defaults.auto_prune && defaults.exclude_subvolumes.is_empty());
        let custom = parse(&format!(
            "{node} keep-environments=5 auto-prune=#false {{
    exclude-subvolume \"/var/lib/docker\"
}}"
        ))?
        .boot_btrfs
        .context("missing boot-btrfs")?;
        assert_eq!(custom.keep_environments, 5);
        assert!(!custom.auto_prune);
        assert_eq!(custom.exclude_subvolumes, ["/var/lib/docker"]);
        for invalid in [
            format!("{node} keep-environments=0"),
            format!("{node} keep-environments=100"),
            format!("{node} auto-prune=1"),
            format!(
                "{node} {{
    exclude-subvolume \"usr/lib/sysimage\"
}}"
            ),
            format!(
                "{node} {{
    exclude-subvolume \"a\"
    exclude-subvolume \"a\"
}}"
            ),
            format!(
                "{node} {{
    keep \"a\"
}}"
            ),
        ] {
            assert!(parse(&invalid).is_err(), "{invalid}");
        }
        Ok(())
    }

    #[test]
    fn boot_btrfs_pcr_keys_sign_ukis_and_rule_out_handover() -> Result<()> {
        let base = r#"
            schema-version 1 kind="image-config"
            publisher "canopa" {
                repository "../repo"
                trust-root "/etc/keys/canopa.trust.json"
            }
        "#;
        let node = r#"boot-btrfs volume="/cps" environments="/cps/@environments" esp="/efi""#;
        let keys = r#"pcr-private-key="/var/lib/sbctl/keys/pcr/private.pem" pcr-public-key="/var/lib/sbctl/keys/pcr/public.pem""#;
        let parse =
            |text: String| parse_image_config(&format!("{base}{text}\n"), Path::new("/tmp"));
        let key = parse(format!("{node} uki=#true {keys}"))?
            .boot_btrfs
            .and_then(|boot| boot.activation.pcr_key)
            .context("missing PCR key")?;
        assert_eq!(
            key.private,
            Path::new("/var/lib/sbctl/keys/pcr/private.pem")
        );
        assert_eq!(key.public, Path::new("/var/lib/sbctl/keys/pcr/public.pem"));
        assert!(parse(format!("{node} uefi=#true {keys}")).is_ok());
        let handover = "\nunattended-upgrade {\n    mode \"stage\"\n    reboot \"handover\"\n}";
        for invalid in [
            format!("{node} {keys}"),
            format!(r#"{node} uki=#true pcr-private-key="/k.pem""#),
            format!(r#"{node} uki=#true pcr-public-key="/k.pem""#),
            format!("{node} uki=#true {keys}{handover}"),
        ] {
            assert!(parse(invalid.clone()).is_err(), "{invalid}");
        }
        assert!(parse(format!("{node} uki=#true{handover}")).is_ok());
        Ok(())
    }

    #[test]
    fn manifest_version_one_requires_its_kind() -> Result<()> {
        let input = "schema-version 1 kind=\"package-manifest\"\npackage \"test/example\" publisher=\"canopa\" version=\"1.0.0-0\"\n";
        let manifest = parse_manifest(input)?;
        assert_eq!(manifest.format, 1);
        assert_eq!(parse_manifest(&manifest_text(&manifest))?, manifest);

        for invalid in [
            input.replace(" kind=\"package-manifest\"", ""),
            input.replace("package-manifest", "build-recipe"),
            input.replace("schema-version 1", "schema-version 2"),
            // KDL 1.0 spellings are not KDL 2.0, whatever features enable on kdl.
            input.replace("1.0.0-0\"", "1.0.0-0\" requires-reboot=true"),
        ] {
            assert!(parse_manifest(&invalid).is_err(), "{invalid}");
        }
        Ok(())
    }

    /// The golden manifest uses every manifest node and property, and is the
    /// canonical text of itself: a change to the bytes CPS writes for a
    /// manifest changes every published digest, so it must be deliberate.
    #[test]
    fn manifest_text_matches_the_golden_bytes() -> Result<()> {
        let golden = include_str!("../tests/golden/package-manifest.kdl");
        let manifest = parse_manifest(golden)?;
        assert_eq!(manifest_text(&manifest), golden);
        Ok(())
    }

    #[test]
    fn fuzz_seeds_parse_and_mutations_round_trip() -> Result<()> {
        // The KDL parser is slow in debug builds, so a few hundred cases.
        crate::test_support::fuzz_seeds("manifest", fuzz_manifest, 300, || {
            Ok(vec![
                include_bytes!("../tests/golden/package-manifest.kdl").to_vec(),
            ])
        })
    }

    #[test]
    fn manifest_rejects_duplicate_properties() {
        let input = r#"
            schema-version 1 kind="package-manifest"
            package "test/example" publisher="canopa" version="1.0.0-0" {
                file "usr/bin/example" mode="0755" owner="root" owner="bin"
            }
        "#;
        let error = parse_manifest(input).unwrap_err();
        assert!(format!("{error:#}").contains("duplicate file property owner"));
    }

    #[test]
    fn packages_cannot_ship_var_or_the_image_state() -> Result<()> {
        let package = |body: &str| {
            format!(
                "schema-version 1 kind=\"package-manifest\"\npackage \"test/example\" publisher=\"canopa\" version=\"1.0.0-0\" {{\n{body}\n}}"
            )
        };
        parse_manifest(&package(
            r#"dir "usr/lib/sysimage" mode="0755"
               dir "srv/var" mode="0755"
               symlink "usr/lib/example" target="/var/lib/example"
               file "usr/lib/tmpfiles.d/example.conf" mode="0644""#,
        ))?
        .validate(false)?;
        for (body, message) in [
            (r#"dir "var" mode="0755""#, "var is under /var"),
            (r#"dir "var/lib/example" mode="0755""#, "tmpfiles.d"),
            (
                r#"file "var/lib/example/db" mode="0644""#,
                "packages never ship /var",
            ),
            (
                r#"symlink "var/run" target="../run""#,
                "var/run is under /var",
            ),
            (
                r#"file "usr/bin/a" mode="0755"
                   hardlink "var/b" target="usr/bin/a""#,
                "var/b is under /var",
            ),
            (
                r#"file "etc/example.conf" mode="0644" preserve=#true original-name="test/old:var/lib/example.conf""#,
                "is under /var",
            ),
            (
                r#"dir "usr/lib/sysimage/cps" mode="0755""#,
                "reserved image state path",
            ),
            (
                r#"file "usr/lib/sysimage/cps/state.sqlite" mode="0644""#,
                "reserved image state path",
            ),
        ] {
            let error = parse_manifest(&package(body))
                .and_then(|manifest| manifest.validate(false))
                .unwrap_err();
            assert!(format!("{error:#}").contains(message), "{body}: {error:#}");
        }
        Ok(())
    }

    #[test]
    fn capability_declarations_round_trip_and_reject_invalid_values() -> Result<()> {
        let package = |body: &str| {
            format!(
                "schema-version 1 kind=\"package-manifest\"\npackage \"test/example\" publisher=\"canopa\" version=\"1.0.0-0\" {{\n{body}\n}}"
            )
        };
        let manifest = parse_manifest(&package(
            r#"provides "cap/runtime" version="2.0.0-0"
               provides "cap/helper"
               require-capability "cap/runtime" version=">=1.0.0-0""#,
        ))?;
        manifest.validate(false)?;
        assert_eq!(parse_manifest(&manifest_text(&manifest))?, manifest);

        for body in [
            r#"provides "cap/runtime"
               provides "cap/runtime" version="2.0.0-0""#,
            r#"provides "cap/runtime" version=">=1.0.0-0""#,
            r#"provides "runtime""#,
            r#"require-capability "runtime""#,
        ] {
            assert!(
                parse_manifest(&package(body))
                    .and_then(|manifest| manifest.validate(false))
                    .is_err(),
                "{body}"
            );
        }
        Ok(())
    }

    #[test]
    fn unattended_upgrade_parses_defaults_options_and_rejects_invalid_configs() -> Result<()> {
        let base = r#"
            schema-version 1 kind="image-config"
            publisher "canopa" {
                repository "../repo"
                trust-root "/etc/keys/canopa.trust.json"
            }
        "#;
        let parse =
            |extra: &str| parse_image_config(&format!("{base}{extra}\n"), Path::new("/tmp"));

        // Omitting the block preserves post-#66 defaults (auto-stage, no auto-reboot).
        let defaults = parse("")?.unattended_upgrade;
        assert_eq!(defaults, UnattendedUpgradeConfig::default());
        assert_eq!(defaults.mode, UnattendedMode::Stage);
        assert_eq!(defaults.reboot, UnattendedReboot::Never);
        assert!(!defaults.base_only);
        assert!(!defaults.advisories_only);
        assert!(defaults.exclude.is_empty());
        assert!(!defaults.autoremove);
        assert!(defaults.reboot_window.is_none());
        assert!(!defaults.reboot_with_users);
        assert!(!defaults.only_on_ac_power);

        // Full configuration block.
        let full = parse(
            r#"
            unattended-upgrade {
                mode "stage"
                base-only #true
                advisories-only #true
                exclude "database/*"
                exclude "apps/critical"
                autoremove #true
                reboot "handover"
                reboot-window "23:30-04:15"
                reboot-with-users #true
                only-on-ac-power #true
            }
            "#,
        )?
        .unattended_upgrade;
        assert_eq!(full.mode, UnattendedMode::Stage);
        assert!(full.base_only);
        assert!(full.advisories_only);
        assert_eq!(
            full.exclude,
            BTreeSet::from(["apps/critical".to_owned(), "database/*".to_owned()])
        );
        assert!(full.autoremove);
        assert_eq!(full.reboot, UnattendedReboot::Handover);
        let window = full.reboot_window.context("missing reboot-window")?;
        assert_eq!(window.to_string(), "23:30-04:15");
        assert!(window.contains(jiff::civil::time(23, 30, 0, 0)));
        assert!(window.contains(jiff::civil::time(0, 0, 0, 0)));
        assert!(window.contains(jiff::civil::time(4, 14, 59, 0)));
        assert!(!window.contains(jiff::civil::time(4, 15, 0, 0)));
        assert!(!window.contains(jiff::civil::time(12, 0, 0, 0)));
        assert!(full.reboot_with_users);
        assert!(full.only_on_ac_power);

        // Same-day window and non-stage modes with reboot="never".
        let daytime = parse(
            r#"
            unattended-upgrade {
                mode "live-and-fetch"
                reboot "never"
                reboot-window "02:00-05:00"
                reboot-with-users #false
            }
            "#,
        )?
        .unattended_upgrade;
        assert_eq!(daytime.mode, UnattendedMode::LiveAndFetch);
        let day_window = daytime.reboot_window.context("missing window")?;
        assert!(day_window.contains(jiff::civil::time(2, 0, 0, 0)));
        assert!(day_window.contains(jiff::civil::time(4, 59, 59, 0)));
        assert!(!day_window.contains(jiff::civil::time(1, 59, 59, 0)));
        assert!(!day_window.contains(jiff::civil::time(5, 0, 0, 0)));

        for (mode, expected) in [
            ("fetch-only", UnattendedMode::FetchOnly),
            ("live-only", UnattendedMode::LiveOnly),
            ("live-and-fetch", UnattendedMode::LiveAndFetch),
            ("stage", UnattendedMode::Stage),
        ] {
            let parsed = parse(&format!("unattended-upgrade {{ mode {mode:?}; }}"))?;
            assert_eq!(parsed.unattended_upgrade.mode, expected);
        }

        for invalid in [
            r#"unattended-upgrade {}
               unattended-upgrade {}"#,
            r#"unattended-upgrade "extra" {}"#,
            r#"unattended-upgrade { mode "auto"; }"#,
            r#"unattended-upgrade { mode "stage"; mode "live-only"; }"#,
            r#"unattended-upgrade { mode "live-and-fetch"; reboot "reboot"; }"#,
            r#"unattended-upgrade { mode "fetch-only"; reboot "handover"; }"#,
            r#"unattended-upgrade { reboot "kexec"; }"#,
            r#"unattended-upgrade { reboot-window "02:00"; }"#,
            r#"unattended-upgrade { reboot-window "2:00-05:00"; }"#,
            r#"unattended-upgrade { reboot-window "24:00-05:00"; }"#,
            r#"unattended-upgrade { reboot-window "02:60-05:00"; }"#,
            r#"unattended-upgrade { reboot-window "02:00-02:00"; }"#,
            r#"unattended-upgrade { exclude "*"; }"#,
            r#"unattended-upgrade { exclude "Bad/Pkg"; }"#,
            r#"unattended-upgrade { exclude "database/*"; exclude "database/*"; }"#,
            r#"unattended-upgrade { base-only "true"; }"#,
            r#"unattended-upgrade { unknown #true; }"#,
        ] {
            assert!(parse(invalid).is_err(), "accepted {invalid}");
        }
        Ok(())
    }

    #[test]
    fn manifest_source_repo_roundtrips_and_validates() -> Result<()> {
        let text = "schema-version 1 kind=\"package-manifest\"\n\
            package \"apps/tool\" publisher=\"canopa\" version=\"1.0.0-1\" \
            homepage=\"https://tool.example.org/\" \
            source-url=\"https://tool.example.org/tool-1.0.0.tar.xz\" \
            source-repo=\"https://github.com/example/tool\" {\n\
            }\n";
        let manifest = parse_manifest(text)?;
        manifest.validate(false)?;
        assert_eq!(
            manifest.source_repo.as_deref(),
            Some("https://github.com/example/tool")
        );
        let emitted = manifest_text(&manifest);
        assert!(emitted.contains("source-repo=\"https://github.com/example/tool\""));
        assert_eq!(parse_manifest(&emitted)?.source_repo, manifest.source_repo);

        let bad = "schema-version 1 kind=\"package-manifest\"\n\
            package \"apps/tool\" publisher=\"canopa\" version=\"1.0.0-1\" \
            source-repo=\"http://github.com/example/tool\" {}\n";
        let bad_manifest = parse_manifest(bad)?;
        assert!(bad_manifest.validate(false).is_err());
        Ok(())
    }
}
