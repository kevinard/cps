//! The signed release composition an image follows, reported by `cps status`,
//! saved plans and `cps upgrade --check` so callers can tell a wider rollout
//! of the same composition apart from a change to what the image installs.

use std::collections::BTreeMap;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::{
    model::{Version, digest},
    repo::{CatalogCheckpoint, ReleaseProfile},
};

const RELEASE_FORMAT: u32 = 1;

/// A signed release profile's composition, with the publication that carried
/// it reported apart. `identity` changes with any signed constraint on what
/// the image installs and stays the same when only the rollout widens.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReleaseIdentity {
    pub(crate) format: u32,
    /// SHA-256 of every signed profile field except `rollout-percentage` and
    /// advisories, together with the publisher, track and profile name.
    pub(crate) identity: String,
    pub(crate) publisher: String,
    pub(crate) track: String,
    pub(crate) architecture: String,
    pub(crate) profile: String,
    pub(crate) roots: BTreeMap<String, Version>,
    /// The exact build of each package: its signed manifest SHA-256.
    pub(crate) packages: BTreeMap<String, String>,
    /// The catalog SHA-256 the profile pins for each companion publisher.
    pub(crate) companions: BTreeMap<String, String>,
    pub(crate) publication: ReleasePublication,
}

/// The primary catalog that carried a composition.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReleasePublication {
    pub(crate) catalog: String,
    pub(crate) sequence: u64,
    /// The share of images the publication admits, 100 without a phased rollout.
    pub(crate) rollout_percentage: u8,
}

impl ReleaseIdentity {
    /// The identity of `profile`, read from the primary catalog at `checkpoint`.
    pub(crate) fn new(
        publisher: &str,
        name: &str,
        checkpoint: &CatalogCheckpoint,
        profile: &ReleaseProfile,
    ) -> Result<Self> {
        let track = checkpoint.track.as_str();
        Ok(Self {
            format: RELEASE_FORMAT,
            identity: identity(publisher, track, name, profile)?,
            publisher: publisher.to_owned(),
            track: track.to_owned(),
            architecture: profile.architecture.clone(),
            profile: name.to_owned(),
            roots: profile.roots.clone(),
            packages: profile.composition.clone(),
            companions: profile
                .companions
                .iter()
                .map(|pin| (pin.publisher.clone(), pin.sha256.clone()))
                .collect(),
            publication: ReleasePublication {
                catalog: checkpoint.catalog.clone(),
                sequence: checkpoint.sequence(),
                rollout_percentage: profile.rollout_percentage.unwrap_or(100),
            },
        })
    }
}

/// SHA-256 over the signed constraints of a profile: everything but its
/// rollout percentage and advisories, which a publisher may change without
/// changing what an image installs.
fn identity(publisher: &str, track: &str, name: &str, profile: &ReleaseProfile) -> Result<String> {
    // Naming every field makes a new profile field a deliberate choice.
    let ReleaseProfile {
        architecture,
        facets,
        facet_overrides,
        companions,
        roots,
        composition,
        elf_library_dirs,
        elf_symbol_versions,
        elf_require_declarations,
        rollout_percentage: _,
        advisories: _,
    } = profile;
    let constraints = serde_json::to_vec(&(
        "cps-release-identity-v1",
        publisher,
        track,
        name,
        architecture,
        facets,
        // Profiles once had variants. The empty map keeps their identities stable.
        BTreeMap::<(), ()>::new(),
        facet_overrides,
        companions,
        roots,
        composition,
        (
            elf_library_dirs,
            elf_symbol_versions,
            elf_require_declarations,
        ),
    ))?;
    Ok(digest(&constraints))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo::CatalogPin;

    fn profile() -> ReleaseProfile {
        ReleaseProfile {
            architecture: "x86_64".into(),
            facets: BTreeMap::new(),
            facet_overrides: Default::default(),
            companions: vec![CatalogPin::primary("seed".into(), "a".repeat(64))],
            roots: [("desktop/base".into(), "1.0.0-0".parse().unwrap())].into(),
            composition: [("desktop/base".into(), "b".repeat(64))].into(),
            elf_library_dirs: Vec::new(),
            elf_symbol_versions: false,
            elf_require_declarations: false,
            rollout_percentage: Some(5),
            advisories: Vec::new(),
        }
    }

    fn of(profile: &ReleaseProfile) -> String {
        identity("canopa", "stable", "desktop", profile).unwrap()
    }

    #[test]
    fn identity_ignores_the_rollout_but_not_the_composition() {
        let base = profile();
        let widened = ReleaseProfile {
            rollout_percentage: Some(25),
            ..profile()
        };
        assert_eq!(of(&widened), of(&base));

        let mut root = profile();
        root.roots
            .insert("apps/editor".into(), "1.0.0-0".parse().unwrap());
        let mut build = profile();
        build
            .composition
            .insert("desktop/base".into(), "c".repeat(64));
        let mut companion = profile();
        companion.companions[0].sha256 = "d".repeat(64);
        for changed in [root, build, companion] {
            assert_ne!(of(&changed), of(&base));
        }
        assert_ne!(
            identity("canopa", "rolling", "desktop", &base).unwrap(),
            of(&base)
        );
    }
}
