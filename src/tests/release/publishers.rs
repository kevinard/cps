//! Publisher catalogs: batched publication, shards, file indexes, and
//! trust root rotation.

use super::*;

#[test]
fn publisher_rotation_survives_partial_sync_and_preserves_pinned_plans() -> Result<()> {
    let f = Fixture::new()?;
    let second_key = Fixture::new()?;
    let third_key = Fixture::new()?;
    let work = f.dir.path();
    let anchor = work.join("root.json");
    let tuf_key = work.join("tuf-key.der");
    let fresh = Timestamp::now().checked_add(jiff::Span::new().hours(24))?;
    sign_root(&anchor, &tuf_key, None)?;
    let cache = work.join("cache");
    let sign = |version| -> Result<PathBuf> {
        let mirror = work.join(format!("mirror-{version}"));
        f.sign_release(&mirror, version, fresh, &anchor, &tuf_key)?;
        Ok(mirror)
    };
    let refresh = |cache: &Path, mirror: &Path| {
        let metadata = Url::from_directory_path(mirror.join("metadata")).unwrap();
        let targets = Url::from_directory_path(mirror.join("targets")).unwrap();
        mirror_release::sync(
            cache,
            &anchor,
            metadata.as_str(),
            targets.as_str(),
            "canopa",
            &f.trust,
        )
    };
    let create = |root: &Path| -> Result<()> {
        create_image(root, &cache, "canopa", &f.trust, "x86_64", BTreeMap::new())?;
        Ok(())
    };
    let install = |root: &Path| {
        plan(
            root,
            Request::Install {
                packages: vec!["desktop/compositor".to_owned()],
            },
        )
    };

    f.package(
        "desktop/compositor",
        "1.0.0-0",
        f.file(COMPOSITOR, "old", "0755", "")?,
    )?;
    let initial = refresh(&cache, &sign(1)?)?;
    create(&f.root)?;
    apply(&f.root, &install(&f.root)?)?;
    let historical = work.join("historical");
    create(&historical)?;
    let saved = install(&historical)?;

    let rotated = rotate_catalog_key(&f.repo, "canopa", &initial, &f.private, &second_key)?;
    let current = f.repo.join("current");
    assert_eq!(fs::read_to_string(&current)?.trim(), rotated);
    let error =
        crate::resign_catalog(&f.repo, "canopa", &second_key.private, &initial).unwrap_err();
    assert!(error.to_string().contains("re-signing base is stale"));
    let error = publish(&f.repo, &f.proto, &f.recipe, &f.private).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("a signing key is not a catalog key of trust root version 2")
    );

    let actions = f.file(COMPOSITOR, "new", "0755", "")?;
    fs::write(
        &f.recipe,
        format!(
            "schema-version 1 kind=\"package-manifest\"\npackage \"desktop/compositor\" publisher=\"canopa\" version=\"2.0.0-0\" {{\n{actions}}}\n"
        ),
    )?;
    publish(&f.repo, &f.proto, &f.recipe, &second_key.private)?;
    let second = fs::read_to_string(&current)?;
    let mirror = sign(2)?;
    let blob = digest(b"new");
    fs::write(
        mirror.join("targets").join(format!("{blob}.blobs-{blob}")),
        b"bad",
    )?;
    let error = refresh(&cache, &mirror).unwrap_err();
    assert!(format!("{error:#}").contains("Hash mismatch"));
    assert_eq!(fs::read_to_string(cache.join("current"))?.trim(), initial);
    assert_eq!(fs::read_to_string(cache.join(".tuf/catalog"))?, second);

    // Simulate the retired signer creating a higher-sequence fork and getting
    // it wrapped in fresh TUF metadata. The publisher checkpoint must win.
    fs::write(&current, format!("{initial}\n"))?;
    with_revoked_history(&f.repo, 1, || {
        for version in ["1.0.0-0", "2.0.0-0", "3.0.0-0"] {
            f.package("test/fork", version, String::new())?;
        }
        Ok(())
    })?;
    let fork = sign(3)?;
    let fork_hash = fs::read_to_string(&current)?;
    fs::write(&current, &second)?;
    let error = refresh(&cache, &fork).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("drops or changes the publisher trust root history")
    );
    assert_eq!(fs::read_to_string(cache.join(".tuf/catalog"))?, second);

    // Only the root key can rotate the trust root; a catalog key cannot.
    let error = rotate_catalog_key(
        &f.repo,
        "canopa",
        second.trim(),
        &second_key.private,
        &third_key,
    )
    .unwrap_err();
    assert!(
        format!("{error:#}").contains("unauthorized key"),
        "{error:#}"
    );
    let latest = rotate_catalog_key(&f.repo, "canopa", second.trim(), &f.private, &third_key)?;
    assert_eq!(fs::read_to_string(&current)?.trim(), latest);
    let newest = sign(4)?;
    assert_eq!(refresh(&cache, &newest)?, latest);
    assert_eq!(refresh(&work.join("new-cache"), &newest)?, latest);
    let old_id = "cps://canopa/desktop/compositor@1.0.0-0";
    assert!(withdraw_package(&f.repo, &second_key.private, old_id).is_err());
    withdraw_package(&f.repo, &third_key.private, old_id)?;
    refresh(&cache, &sign(5)?)?;

    apply(&historical, &saved)?;
    assert_eq!(fs::read_to_string(historical.join(COMPOSITOR))?, "old");
    apply(&f.root, &plan(&f.root, Request::Update)?)?;
    assert_eq!(fs::read_to_string(f.root.join(COMPOSITOR))?, "new");
    assert!(verify(&f.root)?.iter().all(|finding| !finding.is_error));

    // Applying the update advanced the image's pin through version 3, while
    // the image that applied the historical plan keeps version 1.
    let pinned = |root: &Path| -> Result<Vec<u8>> {
        let state = crate::image::Image::open_query(root)?.state()?;
        Ok(state.publishers.as_slice()[0].key.clone())
    };
    let original = read_trust_root(&f.trust)?;
    assert_eq!(pinned(&historical)?, original);
    let advanced = pinned(&f.root)?;
    assert_ne!(advanced, original);
    crate::repo::check_trust_pin_advanced(&original, &advanced)?;
    assert!(crate::repo::check_trust_pin_advanced(&advanced, &original).is_err());
    // The advanced pin rejects the forged catalog that the revoked key
    // signed, even from a cache that never saw the rotation.
    let error = crate::repo::read_fresh_catalog(&f.repo, fork_hash.trim(), "canopa", &advanced)
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("older than the pinned version 3"),
        "{error:#}"
    );
    Ok(())
}

#[test]
fn batched_publications_sign_once_and_rewrite_only_changed_shards() -> Result<()> {
    let f = Fixture::new()?;
    let names: Vec<_> = (0..48)
        .map(|number| format!("bulk/pkg-{number:02}"))
        .collect();
    let mut manifests = Vec::new();
    for name in &names {
        let file = f.file(&format!("usr/share/{name}"), name, "0644", "")?;
        manifests.push(write_manifest(&f, name, "1.0.0-0", &file)?);
    }
    let ids = crate::repo::publish_packages(crate::repo::PublishRequest {
        repo: &f.repo,
        keys: &f.private,
        input: crate::repo::PackageInput::Manifests {
            proto: &f.proto,
            paths: &manifests,
        },
    })?;
    assert_eq!(ids.len(), names.len());
    let first = fs::read_to_string(f.repo.join("current"))?
        .trim()
        .to_owned();
    assert_eq!(object_count(&f.repo, "catalogs")?, 1);
    let shards = object_count(&f.repo, crate::repo::SHARD_OBJECTS)?;
    let key = read_trust_root(&f.trust)?;
    let catalog = crate::repo::read_catalog(&f.repo, &first, "canopa", &key)?;
    assert_eq!(catalog.sequence(), 1);
    assert!(shards > 1 && shards <= names.len());
    assert_eq!(crate::repo::catalog_shards(&f.repo, &first)?.len(), shards);

    // One new package rewrites one shard and the root, nothing else.
    f.package("bulk/late", "1.0.0-0", String::new())?;
    let second = fs::read_to_string(f.repo.join("current"))?
        .trim()
        .to_owned();
    assert_eq!(object_count(&f.repo, "catalogs")?, 2);
    assert_eq!(
        object_count(&f.repo, crate::repo::SHARD_OBJECTS)?,
        shards + 1
    );
    let before: BTreeSet<_> = crate::repo::catalog_shards(&f.repo, &first)?
        .into_iter()
        .collect();
    let after: BTreeSet<_> = crate::repo::catalog_shards(&f.repo, &second)?
        .into_iter()
        .collect();
    assert_eq!(after.difference(&before).count(), 1);
    assert!(before.difference(&after).count() <= 1);

    // Republishing identical manifests changes nothing; the old pin still reads.
    crate::repo::publish_packages(crate::repo::PublishRequest {
        repo: &f.repo,
        keys: &f.private,
        input: crate::repo::PackageInput::Manifests {
            proto: &f.proto,
            paths: &manifests,
        },
    })?;
    assert_eq!(
        fs::read_to_string(f.repo.join("current"))?.trim(),
        second.as_str()
    );
    assert_eq!(
        snapshot(&f.repo, "canopa", &key, Some(&first))?
            .packages
            .len(),
        names.len()
    );
    assert_eq!(
        snapshot(&f.repo, "canopa", &key, None)?.packages.len(),
        names.len() + 1
    );

    // A batch is atomic: one bad manifest publishes none of them.
    let good = write_manifest(&f, "bulk/good", "1.0.0-0", "")?;
    let bad = write_manifest(&f, "bulk/pkg-00", "1.0.0-0", "    require \"bulk/good\"\n")?;
    let error = crate::repo::publish_packages(crate::repo::PublishRequest {
        repo: &f.repo,
        keys: &f.private,
        input: crate::repo::PackageInput::Manifests {
            proto: &f.proto,
            paths: &[good, bad],
        },
    })
    .unwrap_err();
    assert!(format!("{error:#}").contains("already published with different content"));
    assert_eq!(
        fs::read_to_string(f.repo.join("current"))?.trim(),
        second.as_str()
    );

    // A shard that does not match its root commitment is rejected.
    let shard = crate::repo::catalog_shards(&f.repo, &second)?.remove(0);
    let path = f.repo.join(crate::repo::SHARD_OBJECTS).join(&shard);
    let original = fs::read(&path)?;
    fs::write(&path, b"{}")?;
    let error = crate::repo::catalog_bytes(&f.repo, &second).unwrap_err();
    assert!(
        format!("{error:#}").contains("digest mismatch"),
        "{error:#}"
    );
    fs::write(&path, original)?;
    Ok(())
}

#[test]
fn planning_reads_manifests_only_for_the_selected_packages() -> Result<()> {
    let f = Fixture::new()?;
    let library = f.file(LIBRARY, "library", "0644", "")?;
    f.package("library/display", "1.0.0-0", library)?;
    f.package(
        "desktop/compositor",
        "1.0.0-0",
        format!(
            "    require \"library/display\"\n{}",
            f.file(COMPOSITOR, "compositor", "0755", "")?
        ),
    )?;
    for number in 0..16 {
        f.package(&format!("tools/unused-{number}"), "1.0.0-0", String::new())?;
    }
    let key = read_trust_root(&f.trust)?;
    let unused = snapshot(&f.repo, "canopa", &key, None)?
        .packages
        .into_iter()
        .filter(|package| package.manifest.name.starts_with("tools/"))
        .collect::<Vec<_>>();
    f.create()?;
    for package in &unused {
        fs::remove_file(f.repo.join("manifests").join(&package.sha256))?;
    }
    let install = plan(
        &f.root,
        Request::Install {
            packages: vec!["desktop/compositor".into()],
        },
    )?;
    assert_eq!(install.package_changes().len(), 2, "{}", install.summary());
    apply(&f.root, &install)?;
    assert_eq!(fs::read_to_string(f.root.join(COMPOSITOR))?, "compositor");
    let error = plan(
        &f.root,
        Request::Install {
            packages: vec!["tools/unused-0".into()],
        },
    )
    .unwrap_err();
    assert!(
        format!("{error:#}").contains("reading manifest for cps://canopa/tools/unused-0"),
        "{error:#}"
    );
    Ok(())
}

#[test]
fn file_indexes_follow_publications_one_shard_at_a_time() -> Result<()> {
    use crate::query::search_files;

    let f = Fixture::new()?;
    for number in 0..24 {
        let path = format!("usr/share/indexed/file-{number:02}");
        f.package(
            &format!("indexed/pkg-{number:02}"),
            "1.0.0-0",
            f.file(&path, "x", "0644", "")?,
        )?;
    }
    f.create()?;
    crate::enable_file_index(&f.repo, "canopa", &f.private)?;
    let indexes = object_count(&f.repo, "file-indexes")?;
    let current = fs::read_to_string(f.repo.join("current"))?;
    assert_eq!(
        indexes,
        crate::repo::catalog_shards(&f.repo, current.trim())?.len(),
        "one file index per shard of the indexed catalog"
    );
    f.package(
        "indexed/late",
        "1.0.0-0",
        f.file("usr/share/indexed/late-file", "y", "0644", "")?,
    )?;
    assert_eq!(object_count(&f.repo, "file-indexes")?, indexes + 1);
    let found = search_files(&f.root, "late-file")?;
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].package, "cps://canopa/indexed/late@1.0.0-0");
    assert_eq!(search_files(&f.root, "file-07")?.len(), 1);
    Ok(())
}

#[test]
fn a_catalog_resigned_after_a_key_rotation_advances_the_image_trust() -> Result<()> {
    let f = Fixture::new()?;
    let rotated_key = Fixture::new()?;
    f.package(
        "desktop/compositor",
        "1.0.0-0",
        f.file(COMPOSITOR, "first", "0755", "")?,
    )?;
    let first = fs::read_to_string(f.repo.join("current"))?;
    f.create()?;
    let install = plan(
        &f.root,
        Request::Install {
            packages: vec!["desktop/compositor".into()],
        },
    )?;
    apply(&f.root, &install)?;
    let trust = |root: &Path| -> Result<_> {
        let image = crate::image::Image::open_query(root)?;
        Ok((image.publishers()?, image.settings()?.catalog_checkpoints))
    };
    let before = trust(&f.root)?;

    // The publisher revokes its catalog key and re-signs the same packages.
    let rotated = rotate_catalog_key(&f.repo, "canopa", first.trim(), &f.private, &rotated_key)?;
    fs::write(f.repo.join("current"), format!("{rotated}\n"))?;
    let update = plan(&f.root, Request::Update)?;
    assert!(update.changes_image(), "{}", update.summary());
    assert!(
        update
            .summary()
            .contains("Advance the trusted catalog of canopa"),
        "{}",
        update.summary()
    );
    apply(&f.root, &update)?;
    let after = trust(&f.root)?;
    assert_ne!(after.0, before.0, "the pinned trust root did not advance");
    assert_ne!(after.1, before.1, "the catalog checkpoint did not advance");
    assert!(!plan(&f.root, Request::Update)?.changes_image());
    Ok(())
}

#[test]
fn a_resumed_upgrade_keeps_its_trust_pin_advance() -> Result<()> {
    let f = Fixture::new()?;
    let rotated_key = Fixture::new()?;
    f.package(
        "desktop/compositor",
        "1.0.0-0",
        f.file(COMPOSITOR, "first", "0755", "")?,
    )?;
    let first = fs::read_to_string(f.repo.join("current"))?;
    f.create()?;
    apply(
        &f.root,
        &plan(
            &f.root,
            Request::Install {
                packages: vec!["desktop/compositor".into()],
            },
        )?,
    )?;
    let rotated = rotate_catalog_key(&f.repo, "canopa", first.trim(), &f.private, &rotated_key)?;
    fs::write(f.repo.join("current"), format!("{rotated}\n"))?;
    let update = f.file(COMPOSITOR, "next", "0755", "")?;
    fs::write(
        &f.recipe,
        format!(
            "schema-version 1 kind=\"package-manifest\"\npackage \"desktop/compositor\" publisher=\"canopa\" version=\"2.0.0-0\" {{\n{update}}}\n"
        ),
    )?;
    publish(&f.repo, &f.proto, &f.recipe, &rotated_key.private)?;

    // The same upgrade, run through and interrupted then resumed, commits
    // the same trust state.
    let copy = f.dir.path().join("copy");
    let status = std::process::Command::new("cp")
        .arg("-a")
        .arg(&f.root)
        .arg(&copy)
        .status()?;
    assert!(status.success());
    let upgrade = plan(&f.root, Request::Update)?;
    apply(&f.root, &upgrade)?;
    let saved = f.dir.path().join("upgrade.json");
    interrupt_apply_at(&copy, &saved, &upgrade, COMPOSITOR)?;
    crate::apply::resume_transaction(&copy)?;
    let trust = |root: &Path| -> Result<_> {
        let image = crate::image::Image::open_query(root)?;
        Ok((image.publishers()?, image.settings()?.catalog_checkpoints))
    };
    assert_eq!(trust(&copy)?, trust(&f.root)?);
    assert_eq!(fs::read_to_string(copy.join(COMPOSITOR))?, "next");
    Ok(())
}

#[test]
fn a_publication_that_changes_no_installed_package_is_nothing_to_do() -> Result<()> {
    let f = Fixture::new()?;
    f.package(
        "desktop/compositor",
        "1.0.0-0",
        f.file(COMPOSITOR, "first", "0755", "")?,
    )?;
    f.create()?;
    let install = plan(
        &f.root,
        Request::Install {
            packages: vec!["desktop/compositor".into()],
        },
    )?;
    apply(&f.root, &install)?;

    // The publisher adds a package that the image does not install, which
    // moves its catalog but not its trust root.
    f.package(
        "desktop/other",
        "1.0.0-0",
        f.file("usr/bin/other", "other", "0755", "")?,
    )?;
    let update = plan(&f.root, Request::Update)?;
    assert!(!update.changes_image(), "{}", update.summary());
    Ok(())
}

/// Run `publish` as a holder of a revoked catalog key would: with the
/// repository's trust history cut back to `through`.
fn with_revoked_history<T>(
    repo: &Path,
    through: u64,
    publish: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let stash = tempfile::tempdir()?;
    let mut moved = Vec::new();
    for version in through + 1.. {
        let path = crate::repo::trust_root_path(repo, version);
        if !path.exists() {
            break;
        }
        let target = stash.path().join(format!("{version}.json"));
        fs::rename(&path, &target)?;
        moved.push((target, path));
    }
    let result = publish();
    for (from, to) in moved {
        fs::rename(from, to)?;
    }
    result
}

fn object_count(repo: &Path, kind: &str) -> Result<usize> {
    Ok(fs::read_dir(repo.join(kind))?.count())
}

fn write_manifest(f: &Fixture, name: &str, version: &str, body: &str) -> Result<PathBuf> {
    let path = f
        .dir
        .path()
        .join(format!("{}-{version}.kdl", name.replace('/', "-")));
    fs::write(
        &path,
        format!(
            "schema-version 1 kind=\"package-manifest\"\npackage {name:?} publisher=\"canopa\" version={version:?} {{\n{body}}}\n"
        ),
    )?;
    Ok(path)
}
