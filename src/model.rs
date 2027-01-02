use std::{
    borrow::Borrow,
    collections::{BTreeMap, BTreeSet},
    fmt,
    fs::File,
    io::{Read, Seek},
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{file_caps::FileCapabilities, image::accounts};

mod metadata;
mod recorded;
mod selection;
mod track;
mod version;

pub(crate) use recorded::Recorded;
#[cfg(test)]
pub(crate) use selection::PackageFacet;
pub(crate) use selection::{
    DEFAULT_FACETS, Resolved, Selection, facet_pattern_covers, package_pattern_matches,
    validate_facet, validate_facet_pattern, validate_package_pattern, validate_policy,
};
pub(crate) use selection::{FacetSource, ImagePolicy, PackageFacets};
pub(crate) use track::Track;
pub(crate) use version::Version;

pub(crate) const MANIFEST_FORMAT: u32 = 1;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FileDigest {
    pub sha256: String,
    pub size: u64,
}

pub(crate) fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

pub(crate) fn digest_reader(reader: impl Read) -> Result<String> {
    Ok(crate::io_util::hash_reader(reader)?.1)
}

pub(crate) fn validate_digest(hash: &str) -> Result<()> {
    ensure!(
        hash.len() == 64
            && hash
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "invalid SHA-256 digest {hash:?}"
    );
    Ok(())
}

pub(crate) const NIL_UUID: &str = "00000000-0000-0000-0000-000000000000";

pub(crate) fn is_uuid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

pub(crate) fn validate_path(path: &str) -> Result<()> {
    ensure!(
        !path.contains('\0') && path.split('/').all(|part| !matches!(part, "" | "." | "..")),
        "invalid root-relative path {path:?}"
    );
    Ok(())
}

/// The advice given for package content under `/var`.
pub(crate) const VAR_ADVICE: &str = "packages never ship /var, which every boot environment \
     shares and systemd populates at boot. Declare its directories and files with a tmpfiles.d \
     rule in usr/lib/tmpfiles.d, and their accounts with sysusers.d";

/// Whether a root-relative path is `var` or lies beneath it.
pub(crate) fn under_var(path: &str) -> bool {
    path.split('/').next() == Some(crate::image::VAR_DIRECTORY)
}

/// Check a path that a package action names.
///
/// Packages cannot ship the CPS image state or anything at or below `var`. A
/// mounted `/var` is outside the image's filesystem, so CPS could not write
/// there, and the mount point must stay empty in every boot environment.
pub(crate) fn validate_package_path(path: &str) -> Result<()> {
    validate_path(path)?;
    ensure!(
        path.split('/').next() != Some(crate::image::STATE_DIRECTORY),
        "reserved image state path {path}"
    );
    ensure!(!under_var(path), "{path} is under /var: {VAR_ADVICE}");
    Ok(())
}

fn name_component(part: &str) -> bool {
    part.starts_with(|ch: char| ch.is_ascii_lowercase() || ch.is_ascii_digit())
        && part
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
}

/// An architecture name, such as `x86_64` or `aarch64`.
pub(crate) fn validate_architecture(architecture: &str) -> Result<()> {
    ensure!(
        architecture.starts_with(|ch: char| ch.is_ascii_lowercase())
            && architecture
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
        "invalid architecture {architecture:?}"
    );
    Ok(())
}

pub(crate) fn validate_name(name: &str) -> Result<()> {
    ensure!(
        name.split('/').all(name_component),
        "invalid package name {name:?}"
    );
    Ok(())
}

/// Capabilities that publication derives from ELF payloads. Authored
/// manifests cannot declare them.
pub(crate) const ELF_CAPABILITY_PREFIX: &str = "cap/elf/";

fn validate_capability(name: &str) -> Result<()> {
    if let Some(suffix) = name.strip_prefix(ELF_CAPABILITY_PREFIX) {
        // cap/elf/ABI/SONAME or cap/elf/ABI/SONAME/VERSION, where sonames and
        // GNU version names keep their case and characters such as `+`.
        let parts: Vec<_> = suffix.split('/').collect();
        ensure!(
            matches!(parts.len(), 2 | 3)
                && name_component(parts[0])
                && parts[1..].iter().all(|part| elf_name_component(part)),
            "invalid ELF capability name {name:?}"
        );
        return Ok(());
    }
    let suffix = name
        .strip_prefix("cap/")
        .context("capability names must begin with cap/")?;
    validate_name(suffix).with_context(|| format!("invalid capability name {name:?}"))
}

pub(crate) fn elf_name_component(part: &str) -> bool {
    (1..=255).contains(&part.len())
        && !matches!(part, "." | "..")
        && part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
}

pub(crate) fn validate_publisher(publisher: &str) -> Result<()> {
    ensure!(name_component(publisher), "invalid publisher {publisher:?}");
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PackageSpec<'a> {
    pub publisher: Option<&'a str>,
    pub name: &'a str,
    pub version: Option<Version>,
}

impl<'a> PackageSpec<'a> {
    /// Whether the selector's version, if any, names the same release as
    /// `version`. A user writes `@1.0` for `1.0-0`; spelling decides only
    /// between respellings of one release.
    pub(crate) fn accepts(&self, version: &Version) -> bool {
        self.version
            .as_ref()
            .is_none_or(|wanted| wanted.semantic() == version.semantic())
    }

    pub(crate) fn parse(text: &'a str) -> Result<Self> {
        let (publisher, spec) = if let Some(spec) = text.strip_prefix("cps://") {
            let (publisher, spec) = spec.split_once('/').context("package ID has no name")?;
            validate_publisher(publisher)?;
            (Some(publisher), spec)
        } else {
            (None, text)
        };
        let (name, version) = if let Some((name, version)) = spec.split_once('@') {
            (name, Some(version.parse()?))
        } else {
            (spec, None)
        };
        validate_name(name)?;
        Ok(Self {
            publisher,
            name,
            version,
        })
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Dependency {
    Require(DependencyTarget),
    RequireCapability(DependencyTarget),
    Recommend(DependencyTarget),
    Incorporate(DependencyTarget),
    Exclude(DependencyTarget),
    RequireAny {
        alternatives: Vec<DependencyTarget>,
    },
    Conditional {
        target: DependencyTarget,
        predicate: DependencyTarget,
    },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DependencyTarget {
    pub package: String,
    pub version: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OptionalDependency {
    pub target: DependencyTarget,
    pub description: String,
}

impl DependencyTarget {
    pub(crate) fn matches(&self, version: impl Borrow<Version>) -> Result<bool> {
        Ok(VersionConstraint::parse(self.version.as_deref())?.matches(version.borrow()))
    }

    pub(crate) fn matches_capability(&self, manifest: &Manifest) -> Result<bool> {
        let constraint = VersionConstraint::parse(self.version.as_deref())?;
        Ok(manifest.provides_capability(&self.package, &constraint))
    }

    fn validate(&self) -> Result<()> {
        validate_name(&self.package)?;
        VersionConstraint::parse(self.version.as_deref())?;
        Ok(())
    }
}

impl fmt::Display for DependencyTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {}",
            self.package,
            self.version.as_deref().unwrap_or("at any version")
        )
    }
}

impl Dependency {
    fn validate(&self) -> Result<()> {
        match self {
            Self::Require(target) | Self::Recommend(target) | Self::Exclude(target) => {
                target.validate()
            }
            Self::RequireCapability(target) => {
                validate_capability(&target.package)?;
                VersionConstraint::parse(target.version.as_deref())?;
                Ok(())
            }
            Self::Incorporate(target) => {
                ensure!(
                    target.version.is_some(),
                    "incorporate requires a version constraint"
                );
                target.validate()
            }
            Self::RequireAny { alternatives } => {
                ensure!(
                    alternatives.len() >= 2,
                    "require-any needs at least two alternatives"
                );
                let mut seen = BTreeSet::new();
                for target in alternatives {
                    target.validate()?;
                    ensure!(
                        seen.insert((&target.package, &target.version)),
                        "duplicate require-any alternative {target}"
                    );
                }
                Ok(())
            }
            Self::Conditional { target, predicate } => {
                target.validate()?;
                predicate
                    .validate()
                    .context("invalid conditional predicate")
            }
        }
    }
}

/// A comparison in a version constraint. Every operator a manifest or a user
/// can write compares release semantics, so `=1.0` matches `1.0-0`.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Operator {
    /// The same spelling, which names one package ID. Only the planner uses
    /// it; no constraint text parses to it.
    Identical,
    Equal,
    AtLeast,
    AtMost,
    Above,
    Below,
}

impl Operator {
    /// Written operators, longest first so `>=` is not read as `>`.
    const WRITTEN: [(&'static str, Self); 5] = [
        (">=", Self::AtLeast),
        ("<=", Self::AtMost),
        ("=", Self::Equal),
        (">", Self::Above),
        ("<", Self::Below),
    ];
}

#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
pub(crate) struct VersionConstraint(Vec<(Operator, Version)>);

impl VersionConstraint {
    /// Match one package ID's exact spelling, unlike the semantic `=` operator.
    pub(crate) fn exact(version: Version) -> Self {
        Self(vec![(Operator::Identical, version)])
    }

    pub(crate) fn parse(constraint: Option<&str>) -> Result<Self> {
        let clauses = constraint
            .into_iter()
            .flat_map(|constraint| constraint.split(','));
        clauses
            .map(|clause| {
                let clause = clause.trim();
                let (operator, bound) = Operator::WRITTEN
                    .into_iter()
                    .find_map(|(text, op)| clause.strip_prefix(text).map(|value| (op, value)))
                    .with_context(|| format!("invalid constraint {clause:?}"))?;
                Ok((operator, bound.trim_start().parse()?))
            })
            .collect::<Result<Vec<_>>>()
            .map(Self)
    }

    /// Match by release semantics, so `2.0.0` satisfies `=2.0.0-0`.
    pub(crate) fn matches(&self, version: &Version) -> bool {
        self.0.iter().all(|(operator, bound)| {
            let semantic = (version.semantic(), bound.semantic());
            match operator {
                Operator::Identical => version == bound,
                Operator::Equal => semantic.0 == semantic.1,
                Operator::AtLeast => semantic.0 >= semantic.1,
                Operator::AtMost => semantic.0 <= semantic.1,
                Operator::Above => semantic.0 > semantic.1,
                Operator::Below => semantic.0 < semantic.1,
            }
        })
    }

    pub(crate) fn matches_provided(&self, version: Option<&Version>) -> bool {
        version.map_or(self.0.is_empty(), |version| self.matches(version))
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Action {
    File {
        path: String,
        mode: String,
        owner: String,
        group: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        preserve: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        facet: Option<String>,
        #[serde(
            default,
            rename = "variants",
            with = "selection::architecture_record",
            skip_serializing_if = "Option::is_none"
        )]
        architecture: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        sha256: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        size: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        capabilities: Option<FileCapabilities>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        original_name: Option<String>,
    },
    Dir {
        path: String,
        mode: String,
        owner: String,
        group: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        facet: Option<String>,
        #[serde(
            default,
            rename = "variants",
            with = "selection::architecture_record",
            skip_serializing_if = "Option::is_none"
        )]
        architecture: Option<String>,
    },
    Symlink {
        path: String,
        target: String,
        owner: String,
        group: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        facet: Option<String>,
        #[serde(
            default,
            rename = "variants",
            with = "selection::architecture_record",
            skip_serializing_if = "Option::is_none"
        )]
        architecture: Option<String>,
    },
    Hardlink {
        path: String,
        target: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        facet: Option<String>,
        #[serde(
            default,
            rename = "variants",
            with = "selection::architecture_record",
            skip_serializing_if = "Option::is_none"
        )]
        architecture: Option<String>,
    },
}

/// The facet and architecture that select an action.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct Selectors<'a> {
    pub facet: Option<&'a str>,
    pub arch: Option<&'a str>,
}

impl Selectors<'_> {
    /// Whether no image can select both actions, because they target different
    /// architectures.
    fn excludes(&self, other: &Selectors<'_>) -> bool {
        self.arch.is_some() && other.arch.is_some() && self.arch != other.arch
    }

    /// Whether every image that selects `self` also selects `other`.
    fn implies(&self, other: &Selectors<'_>) -> bool {
        other.facet.is_none_or(|facet| self.facet == Some(facet))
            && other.arch.is_none_or(|arch| self.arch == Some(arch))
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Node {
    File {
        sha256: String,
        size: u64,
        mode: u32,
        owner: String,
        group: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        capabilities: Option<FileCapabilities>,
    },
    Dir {
        mode: u32,
        owner: String,
        group: String,
    },
    Symlink {
        target: String,
        owner: String,
        group: String,
    },
    Hardlink {
        target: String,
    },
    Special,
}

/// Who owns the files of an image.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Ownership {
    /// Each file has the owner and group that its manifest names.
    Named,
    /// The unprivileged user who created the image owns every file.
    Creator,
}

impl Node {
    /// A directory that packages create only as the parent of their paths.
    pub(crate) fn implicit_directory() -> Self {
        Self::Dir {
            mode: 0o755,
            owner: accounts::ROOT.to_owned(),
            group: accounts::ROOT.to_owned(),
        }
    }

    pub(crate) fn is_dir(&self) -> bool {
        matches!(self, Self::Dir { .. })
    }

    /// The owner and group names of a file, directory, or symlink.
    pub(crate) fn ownership(&self) -> Option<(&str, &str)> {
        match self {
            Self::File { owner, group, .. }
            | Self::Dir { owner, group, .. }
            | Self::Symlink { owner, group, .. } => Some((owner, group)),
            Self::Hardlink { .. } | Self::Special => None,
        }
    }

    /// This node with another owner and group, if it has them.
    pub(crate) fn with_ownership(&self, owner: &str, group: &str) -> Self {
        let mut node = self.clone();
        if let Self::File {
            owner: old_owner,
            group: old_group,
            ..
        }
        | Self::Dir {
            owner: old_owner,
            group: old_group,
            ..
        }
        | Self::Symlink {
            owner: old_owner,
            group: old_group,
            ..
        } = &mut node
        {
            owner.clone_into(old_owner);
            group.clone_into(old_group);
        }
        node
    }

    pub(crate) fn capabilities(&self) -> Option<&FileCapabilities> {
        match self {
            Self::File { capabilities, .. } => capabilities.as_ref(),
            _ => None,
        }
    }
}

pub(crate) fn copy_payload(source: &File, node: &Node, destination: &mut File) -> Result<()> {
    let Node::File { sha256, size, .. } = node else {
        bail!("expected a file payload");
    };
    ensure!(
        source.metadata()?.len() == *size,
        "payload length mismatch for {sha256}"
    );
    let (copied, actual) = copy_and_digest(source, destination, *size)?;
    ensure!(copied == *size, "payload length mismatch for {sha256}");
    ensure!(actual == *sha256, "payload digest mismatch for {sha256}");
    Ok(())
}

/// Copy `source` into the empty file `destination` and return the length and
/// SHA-256 of what it then holds, at most one byte more than `limit`. Large
/// files share their blocks where the filesystem can; cloning a small file
/// costs more than copying it.
pub(crate) fn copy_and_digest(
    source: &File,
    destination: &mut File,
    limit: u64,
) -> Result<(u64, String)> {
    let limit = limit.saturating_add(1);
    if source.metadata()?.len() >= 256 * 1024
        && rustix::fs::ioctl_ficlone(&*destination, source).is_ok()
    {
        destination.rewind()?;
        return Ok(crate::io_util::hash_reader(
            destination.by_ref().take(limit),
        )?);
    }
    Ok(crate::io_util::copy_and_hash(
        &mut source.take(limit),
        destination,
    )?)
}

pub(crate) fn parse_mode(mode: &str) -> Result<u32> {
    ensure!(
        mode.len() == 4 && mode.bytes().all(|b| (b'0'..=b'7').contains(&b)),
        "expected a four-digit octal mode such as \"0755\" or \"1777\""
    );
    Ok(u32::from_str_radix(mode, 8)?)
}

impl Action {
    pub(crate) fn path(&self) -> &str {
        match self {
            Self::File { path, .. }
            | Self::Dir { path, .. }
            | Self::Symlink { path, .. }
            | Self::Hardlink { path, .. } => path,
        }
    }

    pub(crate) fn selectors(&self) -> Selectors<'_> {
        match self {
            Self::File {
                facet,
                architecture,
                ..
            }
            | Self::Dir {
                facet,
                architecture,
                ..
            }
            | Self::Symlink {
                facet,
                architecture,
                ..
            }
            | Self::Hardlink {
                facet,
                architecture,
                ..
            } => Selectors {
                facet: facet.as_deref(),
                arch: architecture.as_deref(),
            },
        }
    }

    pub(crate) fn preserve(&self) -> bool {
        matches!(self, Self::File { preserve: true, .. })
    }

    pub(crate) fn original_name(&self) -> Option<&str> {
        match self {
            Self::File { original_name, .. } => original_name.as_deref(),
            _ => None,
        }
    }

    /// The managed node of this action. An image whose creator owns every
    /// file records each owner and group as `root`, the name its creator's
    /// IDs read back as.
    pub(crate) fn node(&self, ownership: Ownership) -> Result<Node> {
        let account = |name: &String| match ownership {
            Ownership::Named => name.clone(),
            Ownership::Creator => accounts::ROOT.to_owned(),
        };
        Ok(match self {
            Self::File {
                sha256,
                size,
                mode,
                owner,
                group,
                capabilities,
                ..
            } => Node::File {
                sha256: sha256.clone().context("missing file digest")?,
                size: size.context("missing file size")?,
                mode: parse_mode(mode)?,
                owner: account(owner),
                group: account(group),
                capabilities: *capabilities,
            },
            Self::Dir {
                mode, owner, group, ..
            } => Node::Dir {
                mode: parse_mode(mode)?,
                owner: account(owner),
                group: account(group),
            },
            Self::Symlink {
                target,
                owner,
                group,
                ..
            } => Node::Symlink {
                target: target.clone(),
                owner: account(owner),
                group: account(group),
            },
            Self::Hardlink { target, .. } => Node::Hardlink {
                target: target.clone(),
            },
        })
    }

    fn validate(&self, published: bool) -> Result<()> {
        let path = self.path();
        validate_package_path(path)?;
        let selectors = self.selectors();
        if let Some(facet) = selectors.facet {
            selection::validate_facet(facet)?;
        }
        if let Some(arch) = selectors.arch {
            validate_publisher(arch).context("invalid architecture")?;
        }
        let (owner, group) = match self {
            Self::File {
                mode,
                owner,
                group,
                sha256,
                size,
                preserve,
                capabilities,
                original_name,
                ..
            } => {
                let mode = parse_mode(mode)?;
                ensure!(
                    mode & 0o1000 == 0,
                    "sticky bits are only supported on directories"
                );
                if mode & 0o6000 != 0 {
                    ensure!(
                        owner == accounts::ROOT
                            && mode & 0o111 != 0
                            && mode & 0o022 == 0
                            && !preserve,
                        "setid bits require a root-owned executable with no group or other write access and preserve disabled"
                    );
                    ensure!(
                        capabilities.is_none(),
                        "setid bits cannot be combined with file capabilities"
                    );
                }
                if let Some(original) = original_name {
                    ensure!(*preserve, "original-name requires preserve=#true");
                    let (package, path) = original.split_once(':').context(
                        "original-name must be a package name followed by ':' and a path",
                    )?;
                    validate_name(package)?;
                    validate_package_path(path)?;
                }
                if let Some(capabilities) = capabilities {
                    capabilities.validate_declaration()?;
                    ensure!(
                        owner == accounts::ROOT
                            && mode & 0o111 != 0
                            && mode & 0o022 == 0
                            && !preserve,
                        "file capabilities require a root-owned executable with no group or other write access and preserve disabled"
                    );
                }
                if published {
                    validate_digest(sha256.as_deref().context("missing file digest")?)?;
                    ensure!(size.is_some(), "missing file size");
                } else {
                    ensure!(
                        sha256.is_none() && size.is_none(),
                        "publish derives file digest and size"
                    );
                }
                (owner, group)
            }
            Self::Dir {
                mode, owner, group, ..
            } => {
                ensure!(
                    parse_mode(mode)? & 0o4000 == 0,
                    "setuid directories are not supported"
                );
                (owner, group)
            }
            Self::Symlink {
                target,
                owner,
                group,
                ..
            } => {
                ensure!(
                    !target.is_empty() && !target.contains('\0'),
                    "invalid symlink target"
                );
                (owner, group)
            }
            Self::Hardlink { target, .. } => {
                validate_package_path(target)?;
                ensure!(target != path, "hard link points to itself");
                return Ok(());
            }
        };
        accounts::validate_name(owner).context("invalid owner")?;
        accounts::validate_name(group).context("invalid group")?;
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MediatedLink {
    pub group: String,
    pub priority: i32,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Manifest {
    pub format: u32,
    pub publisher: String,
    pub name: String,
    pub version: Version,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub architecture: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// An SPDX license expression for the packaged content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    /// The upstream project's HTTPS home page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub homepage: Option<String>,
    /// Where the upstream source release can be downloaded over HTTPS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    /// The upstream project's HTTPS source repository (VCS).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_repo: Option<String>,
    #[serde(default)]
    pub dependency: Vec<Dependency>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub provides: BTreeMap<String, Option<Version>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub optional_dependencies: Vec<OptionalDependency>,
    #[serde(default)]
    pub action: Vec<Action>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub mediated_links: BTreeMap<String, MediatedLink>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub systemd: Vec<crate::systemd::Action>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub triggers: Vec<crate::triggers::Trigger>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel: Option<crate::boot::kernel::Kernel>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub requires_reboot: bool,
}

pub(crate) fn validate_summary(summary: &str) -> Result<()> {
    validate_display_text(summary, 256, "package summary")
}

fn validate_display_text(value: &str, max_bytes: usize, label: &str) -> Result<()> {
    ensure!(
        value.len() <= max_bytes
            && !value.trim().is_empty()
            && !value.chars().any(char::is_control),
        "{label} must be nonempty, at most {max_bytes} bytes, and free of control characters"
    );
    Ok(())
}

impl Manifest {
    pub(crate) fn provides_capability(&self, name: &str, constraint: &VersionConstraint) -> bool {
        self.provides
            .get(name)
            .is_some_and(|version| constraint.matches_provided(version.as_ref()))
    }

    pub(crate) fn supports_architecture(&self, architecture: &str) -> bool {
        self.architecture
            .as_deref()
            .is_none_or(|target| target == architecture)
    }

    pub(crate) fn check_architecture(&self, architecture: &str) -> Result<()> {
        if let Some(target) = &self.architecture {
            ensure!(
                target == architecture,
                "{} targets architecture {target}, expected {architecture}",
                self.id()
            );
        }
        Ok(())
    }

    pub(crate) fn with_payloads(
        mut self,
        artifacts: &BTreeMap<String, FileDigest>,
    ) -> Result<Self> {
        for action in &mut self.action {
            if let Action::File {
                path, sha256, size, ..
            } = action
            {
                let file = artifacts
                    .get(path)
                    .with_context(|| format!("missing package payload {path}"))?;
                *sha256 = Some(file.sha256.clone());
                *size = Some(file.size);
            }
        }
        self.validate(true)?;
        Ok(self)
    }

    pub(crate) fn payload_paths(&self) -> BTreeSet<&str> {
        self.action
            .iter()
            .filter_map(|action| match action {
                Action::File { path, .. } => Some(path.as_str()),
                _ => None,
            })
            .collect()
    }

    pub(crate) fn id(&self) -> String {
        format!("cps://{}/{}@{}", self.publisher, self.name, self.version)
    }

    pub(crate) fn validate(&self, published: bool) -> Result<()> {
        ensure!(
            self.format == MANIFEST_FORMAT,
            "unsupported manifest format {}",
            self.format
        );
        validate_publisher(&self.publisher)?;
        validate_name(&self.name)?;
        if let Some(version) = &self.upstream_version {
            validate_display_text(version, 256, "upstream version")?;
        }
        if let Some(architecture) = &self.architecture {
            validate_publisher(architecture).context("invalid package architecture")?;
        }
        if let Some(summary) = &self.summary {
            validate_summary(summary)?;
        }
        if let Some(license) = &self.license {
            metadata::validate_license(license)?;
        }
        if let Some(homepage) = &self.homepage {
            metadata::validate_https_url(homepage).context("invalid homepage")?;
        }
        if let Some(source_url) = &self.source_url {
            metadata::validate_https_url(source_url).context("invalid source-url")?;
        }
        if let Some(source_repo) = &self.source_repo {
            metadata::validate_https_url(source_repo).context("invalid source-repo")?;
        }
        for name in self.provides.keys() {
            validate_capability(name)?;
        }
        for dependency in &self.dependency {
            dependency.validate()?;
        }
        if !published {
            let generated = self
                .provides
                .keys()
                .chain(
                    self.dependency
                        .iter()
                        .filter_map(|dependency| match dependency {
                            Dependency::RequireCapability(target) => Some(&target.package),
                            _ => None,
                        }),
                )
                .find(|name| name.starts_with(ELF_CAPABILITY_PREFIX));
            if let Some(name) = generated {
                bail!(
                    "{name} is reserved for declarations that publication generates from ELF payloads"
                );
            }
        }
        for optional in &self.optional_dependencies {
            optional
                .target
                .validate()
                .with_context(|| format!("optional dependency {}", optional.target.package))?;
            validate_display_text(
                &optional.description,
                1024,
                "optional dependency description",
            )?;
        }
        let mut actions = BTreeMap::<&str, Vec<&Action>>::new();
        for action in &self.action {
            action
                .validate(published)
                .with_context(|| format!("action {}", action.path()))?;
            if let (Some(architecture), Some(target)) =
                (&self.architecture, action.selectors().arch)
            {
                ensure!(
                    architecture == target,
                    "action {} targets {target}, but its package targets {architecture}",
                    action.path()
                );
            }
            let alternatives = actions.entry(action.path()).or_default();
            // One path may carry alternatives only for different architectures, so
            // that no image can select two of them.
            for other in alternatives.iter() {
                ensure!(
                    action.selectors().excludes(&other.selectors()),
                    "duplicate action for {}: actions at one path must target different architectures",
                    action.path()
                );
            }
            alternatives.push(action);
        }
        for action in &self.action {
            if let Action::Hardlink { path, target, .. } = action {
                let selectors = action.selectors();
                ensure!(
                    actions
                        .get(target.as_str())
                        .is_some_and(|targets| targets.iter().any(|target| matches!(
                            target,
                            Action::File {
                                preserve: false,
                                ..
                            }
                        ) && selectors
                            .implies(&target.selectors()))),
                    "hard link {path} requires an immutable file action for {target} in the same package with compatible selectors"
                );
            }
        }
        let mut systemd = BTreeSet::new();
        let mut priorities = BTreeMap::new();
        for (path, link) in &self.mediated_links {
            validate_publisher(&link.group).context("invalid mediator group")?;
            let mut actions = self
                .action
                .iter()
                .filter(|action| action.path() == path)
                .peekable();
            ensure!(
                actions.peek().is_some()
                    && actions.all(|action| matches!(action, Action::Symlink { .. })),
                "mediation requires a symlink action for {path}"
            );
            let priority = priorities.entry(&link.group).or_insert(link.priority);
            ensure!(
                *priority == link.priority,
                "a package must use one priority for mediator {}",
                link.group
            );
        }
        for effect in &self.systemd {
            effect.validate()?;
            ensure!(
                systemd.insert(effect),
                "duplicate {} action for {}",
                effect.kind(),
                effect.name()
            );
            self.require_immutable_file(&effect.path(), effect.kind())?;
        }
        let mut triggers = BTreeSet::new();
        for trigger in &self.triggers {
            trigger.validate()?;
            ensure!(
                triggers.insert(&trigger.name),
                "duplicate trigger {}",
                trigger.name
            );
            if let Some(handler) = &trigger.handler {
                self.require_immutable_file(handler, "trigger")?;
                ensure!(
                    self.action.iter().all(|action| match action {
                        Action::File { path, mode, .. } if path == handler =>
                            parse_mode(mode).is_ok_and(|mode| mode & 0o111 != 0),
                        _ => true,
                    }),
                    "trigger {} handler {handler} must be executable",
                    trigger.name
                );
            }
            for action in &self.action {
                if let Some(output) = trigger
                    .outputs
                    .iter()
                    .find(|output| crate::triggers::covers(output, action.path()))
                {
                    bail!(
                        "trigger {} output {output} covers the packaged path {}",
                        trigger.name,
                        action.path()
                    );
                }
            }
        }
        if let Some(kernel) = &self.kernel {
            kernel.validate()?;
            self.require_immutable_file(&kernel.image(), "kernel-install")?;
            if let Some(path) = kernel.initrd() {
                self.require_immutable_file(&path, "kernel-install")?;
            }
        }
        Ok(())
    }

    fn require_immutable_file(&self, path: &str, operation: &str) -> Result<()> {
        let mut inputs = self
            .action
            .iter()
            .filter(|action| action.path() == path)
            .peekable();
        ensure!(
            inputs.peek().is_some()
                && inputs.all(|action| matches!(
                    action,
                    Action::File {
                        preserve: false,
                        ..
                    }
                )),
            "{operation} requires an immutable file action for {path} in the same package"
        );
        Ok(())
    }
}
