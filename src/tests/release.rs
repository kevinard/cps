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

/// Locate the served file in `mirror/targets/` carrying `(kind, hash)` (whether
/// standalone or inside a pack) by decoding the mirror's `objects.index.zst`.
fn served_target_for_object(
    mirror: &Path,
    kind: mirror_release::ObjectKind,
    hash: &str,
) -> Result<PathBuf> {
    let targets = mirror.join("targets");
    let suffix = format!(".{}", mirror_release::INDEX_TARGET);
    for entry in fs::read_dir(&targets)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.ends_with(&suffix) {
            let bytes = fs::read(entry.path())?;
            let lookup = mirror_release::MirrorIndex::decode(&bytes)?.lookup()?;
            let loc = lookup
                .find(kind, hash)?
                .with_context(|| format!("object {}/{hash} not in mirror index", kind.dir()))?;
            let served = match loc {
                mirror_release::ObjectLocation::Packed { pack_index, .. } => {
                    lookup.index.packs[pack_index].served_name()
                }
                mirror_release::ObjectLocation::Standalone(idx) => {
                    lookup.index.standalone[idx].served_name()
                }
            };
            return Ok(targets.join(served));
        }
    }
    anyhow::bail!(
        "mirror {} has no {}",
        mirror.display(),
        mirror_release::INDEX_TARGET
    )
}

fn served_target_for_blob(mirror: &Path, hash: &str) -> Result<PathBuf> {
    served_target_for_object(mirror, mirror_release::ObjectKind::Blobs, hash)
}

/// Flip one byte in `path` while keeping its length identical so downloads fail
/// hash verification rather than a short-download length check. Returns the
/// original bytes for later restoration.
fn corrupt_same_length(path: &Path) -> Result<Vec<u8>> {
    let original = fs::read(path)?;
    let mut damaged = original.clone();
    damaged[0] ^= 1;
    fs::write(path, damaged)?;
    Ok(original)
}

/// Remove a standalone exported target and its entry from `export/objects.index.zst`.
fn remove_export_standalone(export: &Path, target_name: &str) -> Result<()> {
    fs::remove_file(export.join(target_name))?;
    let idx_path = export.join(mirror_release::INDEX_TARGET);
    let mut index = mirror_release::MirrorIndex::decode(&fs::read(&idx_path)?)?;
    index.standalone.retain(|r| r.target_name() != target_name);
    fs::write(&idx_path, index.encode()?)?;
    Ok(())
}

/// Overwrite a standalone exported target and re-record its stored digest and
/// length in `export/objects.index.zst`, simulating a mirror with valid TUF
/// signatures over tampered target bytes.
fn tamper_export_standalone(export: &Path, target_name: &str, bytes: &[u8]) -> Result<()> {
    fs::write(export.join(target_name), bytes)?;
    let idx_path = export.join(mirror_release::INDEX_TARGET);
    let mut index = mirror_release::MirrorIndex::decode(&fs::read(&idx_path)?)?;
    let rec = index
        .standalone
        .iter_mut()
        .find(|r| r.target_name() == target_name)
        .with_context(|| format!("standalone target {target_name} not in objects.index.zst"))?;
    let new_hash = mirror_release::parse_hash_bytes(&digest(bytes))?;
    let new_len = bytes.len() as u64;
    rec.stored_sha256 = new_hash;
    rec.stored_length = new_len;
    if rec.kind == mirror_release::ObjectKind::Delta {
        rec.obj_sha256 = new_hash;
        rec.obj_length = new_len;
    }
    fs::write(&idx_path, index.encode()?)?;
    Ok(())
}
