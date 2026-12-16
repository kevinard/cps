use std::collections::BTreeSet;

use std::path::Path;

use jiff::Timestamp;
use tough::{editor::signed::PathExists, error::Error as TufError, schema::RoleType};
use url::Url;

use crate::test_tuf as tuf;
use tuf::sign_root;

use super::*;
use crate::{
    attestation::{self, PinnedPackage, Toolchain},
    create_configured_image, fetch_plan, fetch_plan_with_archives, fetch_toolchain,
    kdl_format::{build, parse_manifest},
    list_obsoletions, list_withdrawals,
    model::FileDigest,
    publish_bundle, publish_release,
    query::{Scope, Status, list_packages, package_manifest},
    read_attestation, release as mirror_release,
    repo::{read_trust_root, snapshot},
    withdraw_package,
};

mod builds;
mod mirrors;
mod profiles;
mod publishers;
mod tracks;
mod withdrawals;

/// Rotate the catalog key to `next` with the root key, then re-sign `base`
/// so the current catalog carries the new trust root version.
fn rotate_catalog_key(
    repo: &Path,
    publisher: &str,
    base: &str,
    root: &Path,
    next: &Fixture,
) -> Result<String> {
    crate::rotate_trust(
        repo,
        &crate::TrustDraft {
            catalog_keys: std::slice::from_ref(&next.public),
            ..Default::default()
        },
        root,
    )?;
    crate::resign_catalog(repo, publisher, &next.private, base)
}

fn attach_evidence(
    fixture: &Fixture,
    catalog: &str,
    builder: &Fixture,
) -> Result<(String, Vec<u8>)> {
    let bundle = fixture.dir.path().join("bundle");
    fs::create_dir_all(bundle.join("proto/usr/bin"))?;
    let manifest_bytes = fs::read(&fixture.recipe)?;
    let manifest = parse_manifest(std::str::from_utf8(&manifest_bytes)?)?;
    let key = read_trust_root(&fixture.trust)?;
    let key_hash = digest(&key);
    let publisher = &manifest.publisher;
    let recipe = format!(
        "schema-version 1 kind=\"build-recipe\"\nbuild architecture=\"x86_64\" epoch=1700000000 {{\n\
         toolchain solver=\"sat-v2\" {{\n publisher \"{publisher}\" catalog-sha256=\"{catalog}\" key-sha256=\"{key_hash}\"\n package \"desktop/compositor\"\n }}\n\
         manifest \"manifest.kdl\" sha256=\"{}\"\n script \"true\"\n}}\n",
        digest(&manifest_bytes),
    );
    let release = snapshot(&fixture.repo, &manifest.publisher, &key, Some(catalog))?;
    let payload = fs::read(fixture.proto.join(COMPOSITOR))?;
    let recipe_model = build::parse(&recipe)?;
    let envelope = attestation::sign(
        &crate::repo::SigningKey::open(&builder.private)?,
        attestation::BuildStatement {
            manifests: std::slice::from_ref(&manifest),
            recipe: &recipe_model,
            recipe_bytes: recipe.as_bytes(),
            toolchain: Toolchain {
                publishers: recipe_model.toolchain.clone(),
                absent_bootstrap_packages: Default::default(),
                package_manifests: BTreeMap::from([(
                    "desktop/compositor".to_owned(),
                    PinnedPackage {
                        publisher: publisher.clone(),
                        version: release.packages[0].manifest.version.clone(),
                        sha256: release.packages[0].sha256.clone(),
                    },
                )]),
            },
            artifacts: &BTreeMap::from([(
                COMPOSITOR.to_owned(),
                FileDigest {
                    sha256: digest(&payload),
                    size: payload.len() as u64,
                },
            )]),
            proto: &crate::image::root::Root::open(&fixture.proto)?,
            runs: attestation::BuildRuns::Reproducible,
        },
    )?;
    fs::write(bundle.join("build.kdl"), &recipe)?;
    crate::build::write_explicit_outputs(&bundle, &[("manifest.kdl", &manifest_bytes)])?;
    fs::write(bundle.join("attestation.json"), &envelope)?;
    fs::write(bundle.join("proto").join(COMPOSITOR), payload)?;
    let [id] = &publish_bundle(
        &fixture.repo,
        &bundle,
        &fixture.private,
        &builder.public,
        &digest(recipe.as_bytes()),
    )?[..] else {
        panic!("expected one output");
    };
    Ok((id.clone(), envelope))
}

fn sign_export(
    export: &Path,
    mirror: &Path,
    version: u64,
    expires: Timestamp,
    root: &Path,
    tuf_key: &Path,
) -> Result<()> {
    tuf::sign_export(
        export,
        mirror,
        version,
        expires,
        root,
        tuf_key,
        PathExists::Fail,
    )
}
