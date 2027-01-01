//! TUF mirrors and the client cache: sync, failover, deltas, payload
//! pruning, and rejected replays and forks.

use super::*;

#[test]
fn tuf_retained_catalogs_bootstrap_profiled_images_without_rewinding_current() -> Result<()> {
    let f = Fixture::new()?;
    let seed = Fixture::new()?;
    let payload = "usr/lib/runtime.marker";
    seed.package_as(
        "seed",
        "library/runtime",
        "1.0.0-0",
        seed.file(payload, "old", "0644", "")?,
    )?;
    let previous = fs::read_to_string(seed.repo.join("current"))?;
    seed.package_as(
        "seed",
        "library/runtime",
        "2.0.0-0",
        seed.file(payload, "new", "0644", "")?,
    )?;
    withdraw_package(
        &seed.repo,
        &seed.private,
        "cps://seed/library/runtime@1.0.0-0",
    )?;
    let current = fs::read_to_string(seed.repo.join("current"))?;

    let work = f.dir.path();
    let mirror = work.join("mirror");
    fs::create_dir(&mirror)?;
    let export = mirror.join("export");
    let invalid = mirror_release::export_with_retained(
        &seed.repo,
        "seed",
        &seed.trust,
        &export,
        &[current.trim().to_owned()],
    )
    .unwrap_err();
    assert!(
        invalid
            .to_string()
            .contains("current catalog cannot also be retained")
    );
    assert!(!export.exists());
    mirror_release::export_with_retained(
        &seed.repo,
        "seed",
        &seed.trust,
        &export,
        &[previous.trim().to_owned()],
    )?;
    assert_eq!(fs::read_to_string(export.join("retained"))?, previous);
    assert_eq!(fs::read_to_string(export.join("current"))?, current);

    let anchor = work.join("root.json");
    let tuf_key = work.join("tuf-key.der");
    sign_root(&anchor, &tuf_key, None)?;
    let fresh = Timestamp::now().checked_add(jiff::Span::new().hours(24))?;
    sign_export(&export, &mirror, 1, fresh, &anchor, &tuf_key)?;
    let metadata = Url::from_directory_path(mirror.join("metadata")).unwrap();
    let targets = Url::from_directory_path(mirror.join("targets")).unwrap();
    let seed_cache = work.join("seed-cache");
    let hash = mirror_release::sync_index(
        &seed_cache,
        &anchor,
        metadata.as_str(),
        targets.as_str(),
        "seed",
        &seed.trust,
    )?;
    assert_eq!(hash, current.trim());
    assert_eq!(
        fs::read_to_string(seed_cache.join(".tuf/catalog"))?,
        current
    );
    let key = read_trust_root(&seed.trust)?;
    let now = snapshot(&seed_cache, "seed", &key, None)?;
    assert_eq!(now.packages.len(), 1);
    assert_eq!(
        now.packages[0].manifest.id(),
        "cps://seed/library/runtime@2.0.0-0"
    );
    let blob = format!("blobs/{}", digest(b"old"));
    assert!(!seed_cache.join(&blob).exists());

    f.package(
        "desktop/compositor",
        "1.0.0-0",
        f.file(COMPOSITOR, "compositor", "0755", "")? + "    require \"library/runtime\"\n",
    )?;
    f.package("test/retire", "1.0.0-0", String::new())?;
    fs::write(
        f.repo.join("publish-policy.kdl"),
        format!(
            r#"schema-version 1 kind="publish-policy"
publisher "canopa" {{
    builder-key "builder.der"
    profile "desktop" architecture="x86_64" {{
        package "desktop/compositor"
        facet "devel" #false
        publisher "seed" catalog-sha256={:?} {{
            repository {:?}
            trust-root {:?}
        }}
    }}
}}
"#,
            previous.trim(),
            seed.repo,
            seed.trust
        ),
    )?;
    withdraw_package(&f.repo, &f.private, "cps://canopa/test/retire@1.0.0-0")?;
    let first = fs::read_to_string(f.repo.join("current"))?;
    let primary_root = work.join("primary-root.json");
    let primary_key = work.join("primary-tuf-key.der");
    sign_root(&primary_root, &primary_key, None)?;
    let primary_mirror = work.join("primary-mirror");
    f.sign_release(&primary_mirror, 1, fresh, &primary_root, &primary_key)?;
    let primary_cache = work.join("primary-cache");
    let config = work.join("image.kdl");
    let write_config = |primary: &Path, seed_mirror: &Path| -> Result<()> {
        let endpoint = |mirror: &Path, directory| {
            Url::from_directory_path(mirror.join(directory))
                .unwrap()
                .to_string()
        };
        fs::write(
            &config,
            format!(
                r#"schema-version 1 kind="image-config"
architecture "x86_64"
release-profile "desktop"
facet "devel" #false
publisher "canopa" {{
    repository {:?}
    trust-root {:?}
}}
mirror "canopa" root={primary_root:?} metadata={:?} targets={:?}
publisher "seed" {{
    repository {:?}
    trust-root {:?}
}}
mirror "seed" root={anchor:?} metadata={:?} targets={:?}
"#,
                primary_cache,
                f.trust,
                endpoint(primary, "metadata"),
                endpoint(primary, "targets"),
                seed_cache,
                seed.trust,
                endpoint(seed_mirror, "metadata"),
                endpoint(seed_mirror, "targets"),
            ),
        )?;
        Ok(())
    };
    write_config(&primary_mirror, &mirror)?;
    assert_eq!(mirror_release::sync_profile(&config, true)?, first.trim());
    create_configured_image(&f.root, &config)?;
    let saved = plan(&f.root, Request::InstallProfile)?;
    assert_eq!(saved.catalogs["seed"], previous.trim());
    fetch_plan(&f.root, &saved)?;
    assert_eq!(fs::read(seed_cache.join(&blob))?, b"old");
    let prune_seed = |cache: &Path, images: &[PathBuf], apply| {
        mirror_release::prune_payloads(
            cache,
            "seed",
            &seed.trust,
            mirror_release::CacheRetention {
                catalogs: &[],
                images,
                plans: &[],
            },
            apply,
        )
    };
    assert!(prune_seed(&seed_cache, &[], false)?.blobs.is_empty());

    let full = work.join("full-cache");
    mirror_release::sync(
        &full,
        &anchor,
        metadata.as_str(),
        targets.as_str(),
        "seed",
        &seed.trust,
    )?;
    assert_eq!(fs::read_to_string(full.join("current"))?, current);
    assert_eq!(fs::read(full.join(&blob))?, b"old");

    // The mirror changes its retention list without a new current catalog.
    // The published profile still needs the original companion pin.
    let unretained_mirror = work.join("unretained-mirror");
    seed.sign_publisher_release(&unretained_mirror, 2, fresh, &anchor, &tuf_key, "seed")?;
    mirror_release::sync_index(
        &seed_cache,
        &anchor,
        Url::from_directory_path(unretained_mirror.join("metadata"))
            .unwrap()
            .as_str(),
        Url::from_directory_path(unretained_mirror.join("targets"))
            .unwrap()
            .as_str(),
        "seed",
        &seed.trust,
    )?;
    let orphan = digest(b"unreferenced");
    let orphan_path = seed_cache.join("blobs").join(&orphan);
    fs::write(&orphan_path, b"unreferenced")?;
    assert_eq!(prune_seed(&seed_cache, &[], true)?.blobs, [(orphan, 12)]);
    assert!(!orphan_path.exists());
    assert_eq!(fs::read(seed_cache.join(&blob))?, b"old");

    seed.package_as(
        "seed",
        "library/runtime",
        "3.0.0-0",
        seed.file(payload, "latest", "0644", "")?
            + &seed.file(
                "usr/include/runtime.h",
                "disabled header",
                "0644",
                "facet=\"devel\"",
            )?,
    )?;
    seed.package_as(
        "seed",
        "library/unrelated",
        "1.0.0-0",
        seed.file("usr/lib/unrelated.marker", "unrelated package", "0644", "")?,
    )?;
    let latest = fs::read_to_string(seed.repo.join("current"))?;
    let policy = f.repo.join("publish-policy.kdl");
    fs::write(
        &policy,
        fs::read_to_string(&policy)?.replace(previous.trim(), latest.trim()),
    )?;
    let refresh = work.join("refresh.kdl");
    fs::write(
        &refresh,
        format!(
            "schema-version 1 kind=\"publish-release\"\nrelease \"canopa\" base-sha256={:?} refresh-profiles=#true\n",
            first.trim()
        ),
    )?;
    let second = publish_release(&f.repo, &f.private, &refresh)?;
    let next_primary_mirror = work.join("next-primary-mirror");
    f.sign_release(&next_primary_mirror, 2, fresh, &primary_root, &primary_key)?;
    write_config(&next_primary_mirror, &unretained_mirror)?;
    let error = mirror_release::sync_profile(&config, true).unwrap_err();
    assert!(
        format!("{error:#}").contains(&format!(
            "mirror for seed does not advertise required catalog {}",
            latest.trim()
        )),
        "{error:#}"
    );
    assert_eq!(fs::read_to_string(primary_cache.join("current"))?, first);
    assert_eq!(
        fs::read_to_string(primary_cache.join(".tuf/catalog"))?.trim(),
        second
    );
    assert_eq!(fs::read_to_string(seed_cache.join("current"))?, current);
    assert_eq!(plan(&f.root, Request::InstallProfile)?, saved);
    let error = mirror_release::sync_index(
        &primary_cache,
        &primary_root,
        Url::from_directory_path(next_primary_mirror.join("metadata"))
            .unwrap()
            .as_str(),
        Url::from_directory_path(next_primary_mirror.join("targets"))
            .unwrap()
            .as_str(),
        "canopa",
        &f.trust,
    )
    .unwrap_err();
    assert!(format!("{error:#}").contains("managed by repo sync-profile"));

    let next_seed_mirror = work.join("next-seed-mirror");
    seed.sign_publisher_release(&next_seed_mirror, 3, fresh, &anchor, &tuf_key, "seed")?;
    write_config(&next_primary_mirror, &next_seed_mirror)?;
    let correct_config = fs::read_to_string(&config)?;
    fs::write(
        &config,
        correct_config.replace(
            seed_cache.to_str().unwrap(),
            work.join("different-seed-cache").to_str().unwrap(),
        ),
    )?;
    let error = mirror_release::sync_profile(&config, true).unwrap_err();
    assert!(
        format!("{error:#}")
            .contains("bound to a different release profile or companion cache set")
    );
    let builder = Fixture::new()?;
    let seed_key = format!("    trust-root {:?}", seed.trust);
    fs::write(
        &config,
        correct_config.replace(
            &seed_key,
            &format!(
                "{seed_key}\n    build-trust {{ builder-key {:?}; }}",
                builder.public
            ),
        ),
    )?;
    let error = mirror_release::sync_profile(&config, true).unwrap_err();
    assert!(
        format!("{error:#}")
            .contains("no build attestation for cps://seed/library/runtime@3.0.0-0"),
        "{error:#}"
    );
    assert_eq!(fs::read_to_string(primary_cache.join("current"))?, first);
    assert_eq!(fs::read_to_string(seed_cache.join("current"))?, current);
    assert_eq!(plan(&f.root, Request::InstallProfile)?, saved);
    fs::write(&config, correct_config)?;

    let prefetch = |config: &Path| {
        mirror_release::sync_profile_with_payloads(
            config,
            mirror_release::ProfilePayloads::Composition,
            None,
        )
    };
    let latest_blob = digest(b"latest");
    let latest_target = served_target_for_blob(&next_seed_mirror, &latest_blob)?;
    let saved_target = work.join("latest-target");
    fs::rename(&latest_target, &saved_target)?;
    let error = prefetch(&config).unwrap_err();
    assert!(
        format!("{error:#}").contains("reading target "),
        "{error:#}"
    );
    assert_eq!(fs::read_to_string(primary_cache.join("current"))?, first);
    assert_eq!(fs::read_to_string(seed_cache.join("current"))?, current);
    let mut damaged = fs::read(&saved_target)?;
    damaged[0] ^= 1;
    fs::write(&latest_target, damaged)?;
    let error = prefetch(&config).unwrap_err();
    assert!(format!("{error:#}").contains("Hash mismatch"), "{error:#}");
    assert!(!seed_cache.join("blobs").join(&latest_blob).exists());
    assert_eq!(fs::read_to_string(primary_cache.join("current"))?, first);
    assert_eq!(fs::read_to_string(seed_cache.join("current"))?, current);
    fs::rename(&saved_target, &latest_target)?;

    // The companion can promote before a write failure leaves the previous
    // primary visible. Pruning must protect the old pin through this window.
    let endpoints = primary_cache.join(".tuf/endpoints");
    let saved_endpoints = work.join("previous-endpoints");
    fs::rename(&endpoints, &saved_endpoints)?;
    fs::create_dir(&endpoints)?;
    let error = prefetch(&config).unwrap_err();
    assert_eq!(
        error
            .downcast_ref::<tempfile::PersistError>()
            .unwrap()
            .error
            .kind(),
        std::io::ErrorKind::IsADirectory
    );
    assert_eq!(fs::read_to_string(primary_cache.join("current"))?, first);
    assert_eq!(fs::read_to_string(seed_cache.join("current"))?, latest);
    assert!(prune_seed(&seed_cache, &[], true)?.blobs.is_empty());
    assert_eq!(plan(&f.root, Request::InstallProfile)?, saved);
    fs::remove_dir(&endpoints)?;
    fs::rename(&saved_endpoints, &endpoints)?;
    assert_eq!(prefetch(&config)?, second);
    assert_eq!(
        fs::read_to_string(primary_cache.join("current"))?.trim(),
        second
    );
    assert_eq!(fs::read_to_string(seed_cache.join("current"))?, latest);
    let fresh_root = work.join("fresh-image");
    create_configured_image(&fresh_root, &config)?;
    let new_plan = plan(&fresh_root, Request::InstallProfile)?;
    assert_eq!(new_plan.catalogs["seed"], latest.trim());
    assert_eq!(
        fs::read(seed_cache.join("blobs").join(&latest_blob))?,
        b"latest"
    );
    for bytes in [b"new".as_slice(), b"disabled header", b"unrelated package"] {
        assert!(!seed_cache.join("blobs").join(digest(bytes)).exists());
    }

    let bootstrap_config = work.join("bootstrap.kdl");
    fs::write(
        &bootstrap_config,
        fs::read_to_string(&config)?.replace(
            "release-profile \"desktop\"",
            &format!(
                "release-profile \"desktop\" bootstrap-catalog-sha256={:?}",
                first.trim()
            ),
        ),
    )?;
    let error = mirror_release::sync_profile(&bootstrap_config, true).unwrap_err();
    assert!(format!("{error:#}").contains(&format!(
        "mirror for canopa does not advertise required catalog {}",
        first.trim()
    )));
    assert_eq!(
        fs::read_to_string(primary_cache.join("current"))?.trim(),
        second
    );
    let bootstrap_root = work.join("bootstrap-image");
    create_configured_image(&bootstrap_root, &bootstrap_config)?;
    let error = plan(&bootstrap_root, Request::Update).unwrap_err();
    assert!(format!("{error:#}").contains("cps install --profile first"));
    let bootstrap = plan(&bootstrap_root, Request::InstallProfile)?;
    assert_eq!(bootstrap.catalogs, saved.catalogs);
    assert_eq!(
        list_packages(&bootstrap_root, Scope::Available)?
            .into_iter()
            .find(|row| row.name == "library/runtime")
            .unwrap()
            .id,
        "cps://seed/library/runtime@1.0.0-0"
    );
    assert!(
        prune_seed(&seed_cache, &[], false)?
            .blobs
            .contains(&(digest(b"old"), 3))
    );
    assert!(
        prune_seed(&seed_cache, std::slice::from_ref(&bootstrap_root), false)?
            .blobs
            .is_empty()
    );
    let mut wrong_bootstrap = bootstrap.clone();
    wrong_bootstrap.catalogs = new_plan.catalogs.clone();
    let error = apply(&bootstrap_root, &wrong_bootstrap).unwrap_err();
    assert!(format!("{error:#}").contains("differs from the signed release profile"));
    fetch_plan(&bootstrap_root, &bootstrap)?;
    assert_eq!(apply(&bootstrap_root, &bootstrap)?, 1);
    assert_eq!(apply(&bootstrap_root, &bootstrap)?, 1);
    package_manifest(&bootstrap_root, "cps://seed/library/runtime@1.0.0-0", false)?;
    let upgrade_bootstrap = plan(&bootstrap_root, Request::Update)?;
    assert_eq!(upgrade_bootstrap.catalogs, new_plan.catalogs);
    apply(&bootstrap_root, &upgrade_bootstrap)?;
    package_manifest(&bootstrap_root, "cps://seed/library/runtime@3.0.0-0", false)?;
    assert_eq!(
        fs::read_to_string(primary_cache.join("current"))?.trim(),
        second
    );

    let archive_primary = work.join("archive-primary-mirror");
    let archive_seed = work.join("archive-seed-mirror");
    let archive = work.join("archive-primary-export");
    mirror_release::export_with_retained(
        &f.repo,
        "canopa",
        &f.trust,
        &archive,
        &[first.trim().to_owned()],
    )?;
    sign_export(
        &archive,
        &archive_primary,
        3,
        fresh,
        &primary_root,
        &primary_key,
    )?;
    let archive = work.join("archive-seed-export");
    mirror_release::export_with_retained(
        &seed.repo,
        "seed",
        &seed.trust,
        &archive,
        &[previous.trim().to_owned()],
    )?;
    sign_export(&archive, &archive_seed, 4, fresh, &anchor, &tuf_key)?;

    let cold_primary = work.join("cold-primary-cache");
    let cold_seed = work.join("cold-seed-cache");
    let cold_config = work.join("cold-bootstrap.kdl");
    let configure_cold = |primary: &Path, seed: &Path| -> Result<()> {
        write_config(primary, seed)?;
        fs::write(
            &cold_config,
            fs::read_to_string(&config)?
                .replace(
                    primary_cache.to_str().unwrap(),
                    cold_primary.to_str().unwrap(),
                )
                .replace(seed_cache.to_str().unwrap(), cold_seed.to_str().unwrap())
                .replace(
                    "release-profile \"desktop\"",
                    &format!(
                        "release-profile \"desktop\" bootstrap-catalog-sha256={:?}",
                        first.trim()
                    ),
                ),
        )?;
        Ok(())
    };
    for (primary, seed, missing, hash) in [
        (
            &next_primary_mirror,
            &next_seed_mirror,
            "canopa",
            first.trim(),
        ),
        (&archive_primary, &next_seed_mirror, "seed", previous.trim()),
    ] {
        configure_cold(primary, seed)?;
        let error = mirror_release::sync_profile(&cold_config, true).unwrap_err();
        assert!(
            format!("{error:#}").contains(&format!(
                "mirror for {missing} does not advertise required catalog {hash}"
            )),
            "{error:#}"
        );
        assert!(!cold_primary.join("current").exists());
        assert!(!cold_seed.join("current").exists());
    }
    configure_cold(&archive_primary, &archive_seed)?;
    assert_eq!(prefetch(&cold_config)?, second);
    assert_eq!(
        fs::read_to_string(cold_primary.join("current"))?.trim(),
        second
    );
    assert_eq!(fs::read_to_string(cold_seed.join("current"))?, latest);
    let cold_root = work.join("cold-bootstrap-image");
    create_configured_image(&cold_root, &cold_config)?;
    let cold_plan = plan(&cold_root, Request::InstallProfile)?;
    assert_eq!(cold_plan.catalogs, saved.catalogs);
    assert_eq!(fs::read(cold_seed.join(&blob))?, b"old");
    assert_eq!(
        fs::read(cold_seed.join("blobs").join(&latest_blob))?,
        b"latest"
    );
    assert_eq!(
        fs::read(cold_primary.join("blobs").join(digest(b"compositor")))?,
        b"compositor"
    );
    let unretained_archive = work.join("unretained-archive");
    seed.sign_publisher_release(&unretained_archive, 5, fresh, &anchor, &tuf_key, "seed")?;
    mirror_release::sync_index(
        &cold_seed,
        &anchor,
        Url::from_directory_path(unretained_archive.join("metadata"))
            .unwrap()
            .as_str(),
        Url::from_directory_path(unretained_archive.join("targets"))
            .unwrap()
            .as_str(),
        "seed",
        &seed.trust,
    )?;
    assert!(prune_seed(&cold_seed, &[], true)?.blobs.is_empty());
    fs::rename(&archive_primary, work.join("offline-archive-primary"))?;
    fs::rename(&archive_seed, work.join("offline-archive-seed"))?;
    fs::rename(&unretained_archive, work.join("offline-unretained-archive"))?;
    apply(&cold_root, &cold_plan)?;
    assert_eq!(fs::read(cold_root.join(payload))?, b"old");

    let broken = crate::repo::sign_profile_with_missing_dependency(
        &f.repo,
        "canopa",
        &f.private,
        "desktop",
        "library/runtime",
    )?;
    let broken_mirror = work.join("broken-primary-mirror");
    f.sign_release(&broken_mirror, 3, fresh, &primary_root, &primary_key)?;
    write_config(&broken_mirror, &next_seed_mirror)?;
    let error = mirror_release::sync_profile(&config, true).unwrap_err();
    assert!(
        format!("{error:#}").contains("signed profile package library/runtime with manifest"),
        "{error:#}"
    );
    assert_eq!(
        fs::read_to_string(primary_cache.join("current"))?.trim(),
        second
    );
    assert_eq!(
        fs::read_to_string(primary_cache.join(".tuf/catalog"))?.trim(),
        broken
    );

    fs::rename(&mirror, work.join("offline-mirror"))?;
    fs::rename(&unretained_mirror, work.join("offline-unretained-mirror"))?;
    fs::rename(&next_seed_mirror, work.join("offline-next-seed-mirror"))?;
    fs::rename(
        &next_primary_mirror,
        work.join("offline-next-primary-mirror"),
    )?;
    fs::rename(&broken_mirror, work.join("offline-broken-primary-mirror"))?;
    apply(&f.root, &saved)?;
    assert_eq!(fs::read(f.root.join(payload))?, b"old");
    apply(&fresh_root, &new_plan)?;
    assert_eq!(fs::read(fresh_root.join(payload))?, b"latest");
    let update = plan(&f.root, Request::Update)?;
    assert_eq!(update.request, Request::UpdateProfile);
    assert_eq!(update.catalogs["seed"], latest.trim());
    let staged = work.join("staged-profile");
    crate::boot::stage_directory_copy(&f.root, &staged, &update)?;
    assert_eq!(fs::read(staged.join(payload))?, b"latest");
    assert_eq!(fs::read(f.root.join(payload))?, b"old");
    Ok(())
}

#[test]
fn automatic_payload_pruning_keeps_cached_versions_and_registered_roots() -> Result<()> {
    let f = Fixture::new()?;
    let work = f.dir.path();
    let anchor = work.join("root.json");
    let tuf_key = work.join("tuf-key.der");
    sign_root(&anchor, &tuf_key, None)?;
    let fresh = Timestamp::now().checked_add(jiff::Span::new().hours(24))?;
    let cache = work.join("cache");
    let sync = |version, index_only| -> Result<()> {
        let mirror = work.join(format!("mirror-{version}"));
        f.sign_release(&mirror, version, fresh, &anchor, &tuf_key)?;
        mirror_release::sync_release(mirror_release::SyncRequest {
            repo: &cache,
            trusted_root: &anchor,
            sources: mirror_release::MirrorSources::explicit(mirror_release::Mirror::new(
                Url::from_directory_path(mirror.join("metadata"))
                    .unwrap()
                    .as_str(),
                Url::from_directory_path(mirror.join("targets"))
                    .unwrap()
                    .as_str(),
            )?),
            publisher: "canopa",
            trust_key: &f.trust,
            index_only,
            target: mirror_release::SyncTarget::Current {
                image: None,
                required: &[],
            },
        })?;
        Ok(())
    };
    let package = |version, bytes| {
        f.package(
            "desktop/compositor",
            version,
            f.file(COMPOSITOR, bytes, "0644", "")?,
        )
    };
    let install = |root, version| -> Result<()> {
        create_image(root, &cache, "canopa", &f.trust, "x86_64", BTreeMap::new())?;
        let plan = plan(
            root,
            Request::Install {
                packages: vec![format!("desktop/compositor@{version}")],
            },
        )?;
        apply(root, &plan)?;
        assert!(fs::read_dir(root.join(".cps/stage"))?.next().is_none());
        Ok(())
    };
    let fallback = work.join("fallback");
    let current = work.join("running");
    package("1.0.0-0", "fallback")?;
    sync(1, false)?;
    install(&fallback, "1.0.0-0")?;
    package("2.0.0-0", "obsolete")?;
    package("3.0.0-0", "retained")?;
    package("10.0.0-0", "latest")?;
    f.package(
        "test/other",
        "1.0.0-0",
        f.file(LIBRARY, "other", "0644", "")?,
    )?;
    sync(2, false)?;
    install(&current, "10.0.0-0")?;
    withdraw_package(
        &f.repo,
        &f.private,
        "cps://canopa/desktop/compositor@3.0.0-0",
    )?;
    package("20.0.0-0", "unfetched")?;
    sync(3, true)?;
    let blob = |bytes: &str| cache.join("blobs").join(digest(bytes.as_bytes()));
    let orphan = blob("orphan");
    fs::write(&orphan, b"orphan")?;
    let prune = |versions| -> Result<()> {
        let images = [
            ("running".into(), crate::image::Image::open_query(&current)?),
            (
                "fallback".into(),
                crate::image::Image::open_query(&fallback)?,
            ),
        ];
        let publishers = images[0].1.publishers()?;
        mirror_release::prune_system_payloads(&publishers.as_slice()[0], &images, versions)?;
        Ok(())
    };
    prune(2)?;
    assert!(!orphan.exists());
    assert!(!blob("obsolete").exists());
    assert!(!blob("unfetched").exists());
    for content in ["fallback", "retained", "latest", "other"] {
        assert!(blob(content).is_file(), "missing {content}");
    }
    prune(0)?;
    assert!(!blob("retained").exists());
    assert!(!blob("other").exists());
    fs::rename(work.join("mirror-3"), work.join("offline"))?;
    for (root, expected) in [(&fallback, "fallback"), (&current, "latest")] {
        fs::write(root.join(COMPOSITOR), "damaged")?;
        let repair = plan(
            root,
            Request::Repair {
                packages: Vec::new(),
            },
        )?;
        fetch_plan(root, &repair)?;
        apply(root, &repair)?;
        assert_eq!(fs::read_to_string(root.join(COMPOSITOR))?, expected);
    }
    Ok(())
}

#[test]
fn tuf_payload_pruning_preserves_saved_plans_and_offline_repairs() -> Result<()> {
    let f = Fixture::new()?;
    let builder = Fixture::new()?;
    let work = f.dir.path();
    let anchor = work.join("root.json");
    let tuf_key = work.join("tuf-key.der");
    sign_root(&anchor, &tuf_key, None)?;
    let fresh = Timestamp::now().checked_add(jiff::Span::new().hours(24))?;
    let cache = work.join("cache");
    let sync = |version| -> Result<PathBuf> {
        let mirror = work.join(format!("mirror-{version}"));
        f.sign_release(&mirror, version, fresh, &anchor, &tuf_key)?;
        mirror_release::sync(
            &cache,
            &anchor,
            Url::from_directory_path(mirror.join("metadata"))
                .unwrap()
                .as_str(),
            Url::from_directory_path(mirror.join("targets"))
                .unwrap()
                .as_str(),
            "canopa",
            &f.trust,
        )?;
        Ok(mirror)
    };
    let prune = |catalogs: &[String], images: &[PathBuf], plans: &[Plan], apply| {
        mirror_release::prune_payloads(
            &cache,
            "canopa",
            &f.trust,
            mirror_release::CacheRetention {
                catalogs,
                images,
                plans,
            },
            apply,
        )
    };
    f.package(
        "desktop/compositor",
        "1.0.0-0",
        f.file(COMPOSITOR, "previous", "0644", "")?,
    )?;
    let unsigned_pin = fs::read_to_string(f.repo.join("current"))?;
    let (_, envelope) = attach_evidence(&f, unsigned_pin.trim(), &builder)?;
    crate::enable_file_index(&f.repo, "canopa", &f.private)?;
    let first = sync(1)?;
    let old_catalog = fs::read_to_string(cache.join("current"))?.trim().to_owned();
    let installed = work.join("installed");
    for root in [&installed, &f.root] {
        create_image(root, &cache, "canopa", &f.trust, "x86_64", BTreeMap::new())?;
    }
    assert_eq!(crate::query::search_files(&installed, COMPOSITOR)?.len(), 1);
    let request = Request::Install {
        packages: vec!["desktop/compositor".to_owned()],
    };
    let saved = plan(&f.root, request.clone())?;
    apply(&installed, &plan(&installed, request.clone())?)?;
    let saved_lock = crate::capture_image_lock(&installed)?;
    let pending = work.join("pending-image");
    let pending_config = work.join("pending-image.kdl");
    fs::write(
        &pending_config,
        format!(
            "schema-version 1 kind=\"image-config\"\npublisher \"canopa\" {{\n repository {cache:?}\n trust-root {:?}\n build-trust {{ builder-key {:?}; }}\n}}\n",
            f.trust, builder.public,
        ),
    )?;
    create_configured_image(&pending, &pending_config)?;
    let pending_plan = plan(&pending, request)?;

    f.package(
        "desktop/compositor",
        "2.0.0-0",
        f.file(COMPOSITOR, "latest", "0644", "")?,
    )?;
    withdraw_package(
        &f.repo,
        &f.private,
        "cps://canopa/desktop/compositor@1.0.0-0",
    )?;
    let second = sync(2)?;
    let current = fs::read_to_string(cache.join("current"))?;
    let old_blob = digest(b"previous");
    let new_blob = digest(b"latest");
    let orphan = digest(b"orphan");
    let blob_dir = cache.join("blobs");
    fs::write(blob_dir.join(&orphan), b"orphan")?;
    fs::write(blob_dir.join("local-note"), b"leave this alone")?;
    let unrelated = work.join("unrelated");
    fs::write(&unrelated, b"outside the cache")?;
    let symlink = blob_dir.join(digest(b"unexpected symlink"));
    std::os::unix::fs::symlink(&unrelated, &symlink)?;

    let inventory = cache.join(".tuf/retention").join(current.trim());
    let saved_inventory = fs::read(&inventory)?;
    fs::remove_file(&inventory)?;
    let error =
        prune(&[], &[], &[], true).expect_err("prune accepted a cache without an inventory");
    assert!(format!("{error:#}").contains("cache has no retention inventory"));
    assert!(blob_dir.join(&old_blob).exists() && blob_dir.join(&orphan).exists());
    fs::write(inventory, saved_inventory)?;

    let report = prune(&[], &[], &[], false)?;
    assert_eq!(report.bytes, 14);
    assert!(report.blobs.iter().any(|(hash, _)| hash == &old_blob));
    let report = mirror_release::prune_payloads_with_locks(
        &cache,
        "canopa",
        &f.trust,
        mirror_release::CacheRetention {
            catalogs: &[],
            images: &[],
            plans: &[],
        },
        &[saved_lock],
        false,
    )?;
    assert_eq!(report.blobs, [(orphan.clone(), 6)]);
    assert!(blob_dir.join(&old_blob).exists() && blob_dir.join(&orphan).exists());
    let report = mirror_release::prune_with_registered_roots(
        mirror_release::CachePrune {
            repo: &cache,
            publisher: "canopa",
            trust_key: &f.trust,
            keep: mirror_release::CacheRetention {
                catalogs: &[],
                images: &[],
                plans: &[],
            },
            locks: &[],
            apply: false,
        },
        &[(
            "fallback".into(),
            crate::image::Image::open_query(&installed)?,
        )],
    )?;
    assert_eq!(report.blobs, [(orphan.clone(), 6)]);
    assert_eq!(report.registered_roots[0].id, "fallback");
    assert_eq!(report.registered_roots[0].package_payloads, 1);
    for report in [
        prune(std::slice::from_ref(&old_catalog), &[], &[], false)?,
        prune(&[], std::slice::from_ref(&installed), &[], false)?,
        prune(&[], &[], std::slice::from_ref(&saved), true)?,
    ] {
        assert_eq!(report.blobs, [(orphan.clone(), 6)]);
    }
    assert!(!blob_dir.join(&orphan).exists());
    assert!(blob_dir.join(&old_blob).exists() && blob_dir.join(&new_blob).exists());
    assert!(symlink.symlink_metadata()?.file_type().is_symlink());
    assert_eq!(fs::read(&unrelated)?, b"outside the cache");
    assert!(blob_dir.join("local-note").exists());

    fs::rename(first, work.join("offline-first"))?;
    let offline_second = work.join("offline-second");
    fs::rename(&second, &offline_second)?;
    apply(&f.root, &saved)?;
    assert_eq!(fs::read(f.root.join(COMPOSITOR))?, b"previous");
    fs::write(installed.join(COMPOSITOR), b"damaged")?;
    let repair = plan(
        &installed,
        Request::Repair {
            packages: Vec::new(),
        },
    )?;
    apply(&installed, &repair)?;
    assert_eq!(fs::read(installed.join(COMPOSITOR))?, b"previous");
    assert_eq!(prune(&[], &[], &[], true)?.blobs, [(old_blob.clone(), 8)]);
    assert!(!blob_dir.join(&old_blob).exists());
    assert!(blob_dir.join(new_blob).exists());
    assert_eq!(fs::read_to_string(cache.join("current"))?, current);
    assert_eq!(fs::read_to_string(cache.join(".tuf/catalog"))?, current);
    assert_eq!(
        snapshot(
            &cache,
            "canopa",
            &read_trust_root(&f.trust)?,
            Some(&old_catalog)
        )?
        .packages
        .len(),
        1
    );

    fs::write(installed.join(COMPOSITOR), b"damaged")?;
    let request = Request::Repair {
        packages: Vec::new(),
    };
    let repair = plan(&installed, request.clone())?;
    fs::rename(&offline_second, &second)?;
    let error = fetch_plan(&installed, &repair).unwrap_err();
    assert!(
        format!("{error:#}").contains(&format!("blobs/{old_blob}")),
        "{error:#}"
    );
    fs::rename(&second, &offline_second)?;

    let provision_archive = |repo: &Path, pin: &str, name: &str| -> Result<(PathBuf, PathBuf)> {
        let targets = work.join(format!("{name}-targets"));
        mirror_release::export_archive(repo, "canopa", &f.trust, &targets, pin, false)?;
        let mirror = work.join(format!("{name}-mirror"));
        sign_export(&targets, &mirror, 1, fresh, &anchor, &tuf_key)?;
        let archive = work.join(name);
        assert_eq!(
            mirror_release::sync_release(mirror_release::SyncRequest {
                repo: &archive,
                trusted_root: &anchor,
                sources: mirror_release::MirrorSources::explicit(mirror_release::Mirror::new(
                    Url::from_directory_path(mirror.join("metadata"))
                        .unwrap()
                        .as_str(),
                    Url::from_directory_path(mirror.join("targets"))
                        .unwrap()
                        .as_str()
                )?),
                publisher: "canopa",
                trust_key: &f.trust,
                index_only: true,
                target: mirror_release::SyncTarget::Archive(pin),
            })?,
            pin
        );
        Ok((mirror, archive))
    };
    let restore = |archive: &Path| {
        fetch_plan_with_archives(
            &installed,
            &repair,
            &[("canopa".into(), archive.to_owned())],
        )
    };
    let error = restore(&cache).unwrap_err();
    assert!(format!("{error:#}").contains("archive cache requires repo sync --archive-catalog"));
    let fork = work.join("fork");
    let actions = f.file(COMPOSITOR, "different", "0644", "")?;
    fs::write(
        &f.recipe,
        format!(
            "schema-version 1 kind=\"package-manifest\"\npackage \"desktop/compositor\" publisher=\"canopa\" version=\"1.0.0-0\" {{\n{actions}}}\n"
        ),
    )?;
    // The same keys sign a different history.
    fs::create_dir_all(fork.join("trust"))?;
    fs::copy(f.repo.join("trust/1.json"), fork.join("trust/1.json"))?;
    publish(&fork, &f.proto, &f.recipe, &f.private)?;
    let fork_pin = fs::read_to_string(fork.join("current"))?;
    let (_, fork_cache) = provision_archive(&fork, fork_pin.trim(), "fork-cache")?;
    let error = restore(&fork_cache).unwrap_err();
    assert!(
        format!("{error:#}").contains("installed manifest digest differs from the signed catalog")
    );
    assert!(!blob_dir.join(&old_blob).exists());

    let (archive_mirror, archive) = provision_archive(&f.repo, &old_catalog, "old-archive")?;
    let archive_blob = archive.join("blobs").join(&old_blob);
    assert!(!archive_blob.exists());
    let target = served_target_for_blob(&archive_mirror, &old_blob)?;
    let saved_archive_target = fs::read(&target)?;
    fs::write(&target, b"tampered")?;
    let error = restore(&archive).unwrap_err();
    assert!(format!("{error:#}").contains("Hash mismatch"), "{error:#}");
    assert!(!archive_blob.exists());
    assert!(!blob_dir.join(&old_blob).exists());
    fs::write(&target, &saved_archive_target)?;
    assert_eq!(restore(&archive)?, 1);
    assert_eq!(fs::read(&archive_blob)?, b"previous");
    assert_eq!(fs::read(blob_dir.join(&old_blob))?, b"previous");
    fs::rename(&archive_mirror, work.join("offline-archive"))?;
    fs::write(blob_dir.join(&old_blob), b"tampered")?;
    assert_eq!(restore(&archive)?, 1);
    assert_eq!(fs::read(installed.join(COMPOSITOR))?, b"damaged");
    assert_eq!(plan(&installed, request)?, repair);
    apply(&installed, &repair)?;
    assert!(verify(&installed)?.is_empty());
    assert_eq!(fs::read(installed.join(COMPOSITOR))?, b"previous");
    assert_eq!(fs::read_to_string(cache.join("current"))?, current);
    assert_eq!(fs::read_to_string(cache.join(".tuf/catalog"))?, current);
    assert!(!archive.join("current").exists());

    // Recreate the cache at the image's original path from the newer mirror,
    // which no longer exports the saved plan's catalog or manifest.
    fs::rename(&cache, work.join("original-cache"))?;
    fs::rename(&offline_second, &second)?;
    assert_eq!(
        mirror_release::sync_index(
            &cache,
            &anchor,
            Url::from_directory_path(second.join("metadata"))
                .unwrap()
                .as_str(),
            Url::from_directory_path(second.join("targets"))
                .unwrap()
                .as_str(),
            "canopa",
            &f.trust,
        )?,
        current.trim()
    );
    fs::rename(&second, &offline_second)?;
    let restored_catalog = cache.join("catalogs").join(&old_catalog);
    let old_manifest = snapshot(
        &archive,
        "canopa",
        &read_trust_root(&f.trust)?,
        Some(&old_catalog),
    )?
    .packages
    .remove(0)
    .sha256;
    let restored_manifest = cache.join("manifests").join(old_manifest);
    let restored_evidence = cache.join("attestations").join(digest(&envelope));
    assert!(
        !restored_catalog.exists() && !restored_manifest.exists() && !restored_evidence.exists()
    );
    let error = fetch_plan(&pending, &pending_plan).unwrap_err();
    assert!(
        format!("{error:#}").contains("reading signed catalog"),
        "{error:#}"
    );
    let mut stale = pending_plan.clone();
    stale.base_revision += 1;
    let archives = [("canopa".to_owned(), archive.clone())];
    let error = fetch_plan_with_archives(&pending, &stale, &archives).unwrap_err();
    assert!(format!("{error:#}").contains("stale plan"));
    assert!(!restored_catalog.exists());
    let archived_evidence = archive.join("attestations").join(digest(&envelope));
    let saved_evidence = fs::read(&archived_evidence)?;
    fs::write(&archived_evidence, b"corrupt archive evidence")?;
    let error = fetch_plan_with_archives(&pending, &pending_plan, &archives).unwrap_err();
    assert!(format!("{error:#}").contains("digest mismatch for repository object attestations"));
    assert!(!restored_catalog.exists());
    fs::write(&archived_evidence, saved_evidence)?;
    assert_eq!(
        fetch_plan_with_archives(&pending, &pending_plan, &archives)?,
        1
    );
    assert!(restored_catalog.is_file());
    assert_eq!(fs::read(&restored_evidence)?, envelope);
    fs::write(&restored_manifest, b"corrupt manifest")?;
    fs::write(&restored_evidence, b"corrupt attestation")?;
    assert!(fetch_plan(&pending, &pending_plan).is_err());
    assert_eq!(
        fetch_plan_with_archives(&pending, &pending_plan, &archives)?,
        1
    );
    apply(&pending, &pending_plan)?;
    assert!(verify(&pending)?.is_empty());
    assert_eq!(fs::read(pending.join(COMPOSITOR))?, b"previous");
    assert_eq!(fs::read_to_string(cache.join("current"))?, current);
    assert_eq!(fs::read_to_string(cache.join(".tuf/catalog"))?, current);
    Ok(())
}

#[test]
fn image_rejects_catalog_replay_and_retired_signer_forks_without_cache_history() -> Result<()> {
    let f = Fixture::new()?;
    let rotated_key = Fixture::new()?;
    let current = f.repo.join("current");
    f.package(
        "desktop/compositor",
        "1.0.0-0",
        f.file(COMPOSITOR, "first", "0755", "")?,
    )?;
    let first = fs::read_to_string(&current)?;
    f.create()?;
    let request = Request::Install {
        packages: vec!["desktop/compositor".into()],
    };
    let mut stale_plan = plan(&f.root, request.clone())?;

    f.package("test/fork", "1.0.0-0", String::new())?;
    let equal_fork = fs::read_to_string(&current)?;
    f.package("test/fork", "2.0.0-0", String::new())?;
    let higher_fork = fs::read_to_string(&current)?;
    fs::write(&current, &first)?;
    let rotated = rotate_catalog_key(&f.repo, "canopa", first.trim(), &f.private, &rotated_key)?;

    let install = plan(&f.root, request.clone())?;
    interrupt_apply_at(
        &f.root,
        &f.dir.path().join("checkpointed-install.json"),
        &install,
        COMPOSITOR,
    )?;
    fs::write(&current, &first)?;
    let revision = apply(&f.root, &install)?;
    stale_plan.base_revision = revision;
    let error = apply(&f.root, &stale_plan).unwrap_err();
    assert!(format!("{error:#}").contains("publisher catalog rollback or fork"));

    // The resumed install advanced the pin to the rotated trust root, so
    // catalogs signed under the first one are refused before the replay
    // check sees them.
    for (rejected, reason) in [
        (&first, "older than the pinned version 2"),
        (&equal_fork, "older than the pinned version 2"),
        (&higher_fork, "older than the pinned version 2"),
    ] {
        fs::write(&current, rejected)?;
        let error = plan(&f.root, request.clone()).unwrap_err();
        assert!(format!("{error:#}").contains(reason), "{error:#}");
        let error = list_packages(&f.root, Scope::Available).unwrap_err();
        assert!(format!("{error:#}").contains(reason), "{error:#}");
        assert_eq!(list_packages(&f.root, Scope::Installed)?.len(), 1);
    }

    fs::write(&current, format!("{rotated}\n"))?;
    let update = f.file(COMPOSITOR, "next", "0755", "")?;
    fs::write(
        &f.recipe,
        format!(
            "schema-version 1 kind=\"package-manifest\"\npackage \"desktop/compositor\" publisher=\"canopa\" version=\"2.0.0-0\" {{\n{update}}}\n"
        ),
    )?;
    publish(&f.repo, &f.proto, &f.recipe, &rotated_key.private)?;
    fs::remove_file(f.repo.join("catalogs").join(&rotated))?;
    apply(&f.root, &plan(&f.root, Request::Update)?)?;
    assert_eq!(fs::read_to_string(f.root.join(COMPOSITOR))?, "next");
    Ok(())
}

#[test]
fn profiled_image_rejects_higher_sequence_forks_without_cache_history() -> Result<()> {
    let f = Fixture::new()?;
    f.package("desktop/base", "1.0.0-0", String::new())?;
    for name in [
        "initial",
        "retired",
        "successor",
        "fork-one",
        "fork-two",
        "fork-three",
    ] {
        f.package(&format!("test/{name}"), "1.0.0-0", String::new())?;
    }
    let set_policy = |elf: &str| {
        fs::write(
            f.repo.join("publish-policy.kdl"),
            format!(
                r#"schema-version 1 kind="publish-policy"
publisher "canopa" {{
    builder-key "unused.der"
    profile "desktop" architecture="x86_64" {{
        package "desktop/base"
        {elf}
    }}
}}
"#,
            ),
        )
    };
    let retire = |name| {
        withdraw_package(
            &f.repo,
            &f.private,
            &format!("cps://canopa/test/{name}@1.0.0-0"),
        )
    };
    let current = f.repo.join("current");
    set_policy("")?;
    retire("initial")?;
    let branch = fs::read_to_string(&current)?;
    let elf = r#"elf-check { library-dir "/usr/lib"; }"#;
    set_policy(elf)?;
    retire("retired")?;
    let applied = fs::read_to_string(&current)?;
    let config = f.dir.path().join("image.kdl");
    fs::write(
        &config,
        format!(
            r#"schema-version 1 kind="image-config"
architecture "x86_64"
release-profile "desktop"
publisher "canopa" {{ repository {:?}; trust-root {:?}; }}
"#,
            f.repo, f.trust,
        ),
    )?;
    create_configured_image(&f.root, &config)?;
    apply(&f.root, &plan(&f.root, Request::InstallProfile)?)?;

    retire("successor")?;
    let successor = fs::read_to_string(&current)?;
    let good_plan = plan(&f.root, Request::Update)?;
    fs::write(&current, branch)?;
    set_policy("")?;
    retire("fork-one")?;
    retire("fork-two")?;
    let weaker = fs::read_to_string(&current)?;
    set_policy(elf)?;
    retire("fork-three")?;
    let resurrection = fs::read_to_string(&current)?;
    fs::remove_file(f.repo.join("catalogs").join(applied.trim()))?;

    for (fork, reason) in [
        (
            &weaker,
            "release drops ELF checking for signed profile desktop",
        ),
        (
            &resurrection,
            "release drops or changes the withdrawal for cps://canopa/test/retired",
        ),
    ] {
        fs::write(&current, fork)?;
        {
            let image = crate::image::Image::open_query(&f.root)?;
            let settings = image.settings()?;
            let (checkpoint, _) = crate::repo::release_profile(
                &f.repo,
                "canopa",
                &read_trust_root(&f.trust)?,
                None,
                "desktop",
            )?;
            let publishers = image.publishers()?;
            let canopa = publishers.get("canopa").expect("configured publisher");
            settings.check_catalog(canopa, &checkpoint)?;
        }
        for error in [
            plan(&f.root, Request::Update).unwrap_err(),
            list_packages(&f.root, Scope::Available).unwrap_err(),
            package_manifest(&f.root, "desktop/base", true).unwrap_err(),
        ] {
            assert!(format!("{error:#}").contains(reason), "{error:#}");
        }
        let mut changed = good_plan.clone();
        changed
            .catalogs
            .insert("canopa".into(), fork.trim().to_owned());
        let error = fetch_plan(&f.root, &changed).unwrap_err();
        assert!(format!("{error:#}").contains(reason), "{error:#}");
        let error = apply(&f.root, &changed).unwrap_err();
        assert!(format!("{error:#}").contains(reason), "{error:#}");
    }
    fs::write(&current, successor)?;
    assert_eq!(plan(&f.root, Request::Update)?, good_plan);
    apply(&f.root, &good_plan)?;
    assert!(verify(&f.root)?.iter().all(|finding| !finding.is_error));
    Ok(())
}

#[test]
fn offline_verification_checks_catalog_admission_and_pending_archives() -> Result<()> {
    let f = Fixture::new()?;
    let install = |name: &str| {
        plan(
            &f.root,
            Request::Install {
                packages: vec![name.to_owned()],
            },
        )
    };
    f.package("test/retired", "1.0.0-0", String::new())?;
    f.create()?;
    apply(&f.root, &install("test/retired")?)?;
    withdraw_package(&f.repo, &f.private, "cps://canopa/test/retired@1.0.0-0")?;

    const SECOND: &str = "usr/share/test/second";
    f.package(
        "desktop/compositor",
        "1.0.0-0",
        // Executables go last within a package, so SECOND follows COMPOSITOR.
        f.file(COMPOSITOR, "first", "0755", "")? + &f.file(SECOND, "second", "0755", "")?,
    )?;
    let plan = install("desktop/compositor")?;
    let saved = f.dir.path().join("pending.json");
    interrupt_apply_at(&f.root, &saved, &plan, COMPOSITOR)?;
    fs::remove_file(saved)?;
    fs::rename(&f.repo, f.repo.with_extension("offline"))?;
    let db = rusqlite::Connection::open(f.root.join(".cps/state.sqlite"))?;
    let status = crate::transaction_status(&f.root)?;
    assert_eq!(status.revision, 1);
    let pending = status.pending.unwrap();
    assert_eq!(pending.plan_id, plan.id()?);
    assert_eq!(pending.target_revision, 2);
    assert!(!pending.files_ready);
    assert_eq!(pending.plan_summary, plan.summary());
    let journal: String =
        db.query_row("SELECT data FROM pending WHERE id=1", [], |row| row.get(0))?;
    // Each recorded text must match the digest the journal keeps for it.
    for (record, field, reason) in [
        ("plan", "payload_bytes", "journaled plan digest mismatch"),
        ("next", "settings", "journaled image state digest mismatch"),
    ] {
        let mut tampered: serde_json::Value = serde_json::from_str(&journal)?;
        let mut text: serde_json::Value =
            serde_json::from_str(tampered["journaled"][record].as_str().unwrap())?;
        if field == "settings" {
            text["settings"]["revision"] = 0.into();
        } else {
            text[field] = 0.into();
        }
        tampered["journaled"][record] = text.to_string().into();
        db.execute(
            "UPDATE pending SET data=?1 WHERE id=1",
            [tampered.to_string()],
        )?;
        let error = crate::apply::resume_transaction(&f.root).unwrap_err();
        assert!(format!("{error:#}").contains(reason), "{error:#}");
        assert!(!f.root.join(SECOND).exists());
    }
    db.execute("UPDATE pending SET data=?1 WHERE id=1", [&journal])?;
    let archive: Vec<u8> = db.query_row(
        "SELECT catalog FROM catalog_archives WHERE publisher='canopa'",
        [],
        |row| row.get(0),
    )?;
    db.execute("DELETE FROM catalog_archives WHERE publisher='canopa'", [])?;
    let error = crate::apply::resume_transaction(&f.root).unwrap_err();
    assert!(format!("{error:#}").contains("reading the archived catalog for canopa"));
    assert!(!f.root.join(SECOND).exists());
    db.execute(
        "INSERT INTO catalog_archives VALUES ('canopa', ?1)",
        [&archive],
    )?;
    let payload = f.root.join(".cps/stage").join(digest(b"second"));
    fs::write(&payload, b"broken")?;
    let error = crate::apply::resume_transaction(&f.root).unwrap_err();
    assert!(format!("{error:#}").contains("is corrupt"));
    assert!(!f.root.join(SECOND).exists());
    fs::write(&payload, b"second")?;
    assert_eq!(crate::apply::resume_transaction(&f.root)?, Some(2));
    assert!(!payload.exists());
    assert_eq!(crate::apply::resume_transaction(&f.root)?, None);
    let status = crate::transaction_status(&f.root)?;
    assert_eq!(status.revision, 2);
    assert!(status.pending.is_none());
    fs::write(&payload, b"second")?;
    assert_eq!(apply(&f.root, &plan)?, 2);
    assert!(!payload.exists());
    assert_eq!(fs::read_to_string(f.root.join(SECOND))?, "second");
    assert!(verify(&f.root)?.is_empty());

    let raw_doc: Vec<u8> = db.query_row(
        "SELECT document FROM installed WHERE name='test/retired'",
        [],
        |row| row.get(0),
    )?;
    let document = if raw_doc.starts_with(b"\x28\xb5\x2f\xfd") {
        String::from_utf8(crate::io_util::decompress_bytes(&raw_doc, 1 << 20)?)?
    } else {
        String::from_utf8(raw_doc)?
    };
    let edited = format!("{document}\n");
    db.execute(
        "UPDATE installed SET document=?1, sha256=?2 WHERE name='test/retired'",
        (edited.as_bytes(), digest(edited.as_bytes())),
    )?;
    let error = verify(&f.root).unwrap_err();
    assert!(
        format!("{error:#}").contains("installed manifest digest differs from the signed catalog")
    );
    let error = crate::verify_pristine(&f.root).unwrap_err();
    assert!(
        format!("{error:#}").contains("installed manifest digest differs from the signed catalog")
    );
    Ok(())
}

#[test]
fn mirror_failover_covers_outages_corruption_and_stale_mirrors() -> Result<()> {
    let fixture = Fixture::new()?;
    let work = fixture.dir.path();
    let anchor = work.join("root.json");
    let tuf_key = work.join("tuf-key.der");
    sign_root(&anchor, &tuf_key, None)?;
    let corrupt = work.join("corrupt");
    let replica = work.join("replica");
    let missing = work.join("missing");
    let cache = work.join("cache");
    let content = "payload";
    fixture.package(
        "desktop/compositor",
        "1.0.0-0",
        fixture.file(COMPOSITOR, content, "0755", "")?,
    )?;
    let fresh = Timestamp::now().checked_add(jiff::Span::new().hours(24))?;
    fixture.sign_release(&replica, 1, fresh, &anchor, &tuf_key)?;
    // The first mirror serves valid metadata and a damaged payload.
    fs::create_dir(&corrupt)?;
    for directory in ["metadata", "targets"] {
        fs::create_dir(corrupt.join(directory))?;
        for entry in fs::read_dir(replica.join(directory))? {
            let entry = entry?;
            fs::copy(
                entry.path(),
                corrupt.join(directory).join(entry.file_name()),
            )?;
        }
    }
    let blob = digest(content.as_bytes());
    fs::write(
        corrupt.join("targets").join(format!("{blob}.blobs-{blob}")),
        b"damaged",
    )?;
    let url = |path: &Path| Url::from_directory_path(path).unwrap().to_string();
    let sync = |cache: &Path, mirrors: &[&Path], index_only| {
        let (first, rest) = mirrors.split_first().unwrap();
        mirror_release::sync_release(mirror_release::SyncRequest {
            repo: cache,
            trusted_root: &anchor,
            sources: mirror_release::MirrorSources::explicit(
                mirror_release::Mirror::from_base(&url(first))?
                    .with_fallbacks(&rest.iter().map(|path| url(path)).collect::<Vec<_>>())?,
            ),
            publisher: "canopa",
            trust_key: &fixture.trust,
            index_only,
            target: mirror_release::SyncTarget::Current {
                image: None,
                required: &[],
            },
        })
    };
    // An outage, then a digest failure, both move on to the next mirror.
    sync(
        &work.join("full-cache"),
        &[&missing, &corrupt, &replica],
        false,
    )?;
    assert_eq!(
        fs::read_to_string(work.join("full-cache/blobs").join(&blob))?,
        content
    );
    sync(&cache, &[&corrupt, &missing, &replica], true)?;
    assert_eq!(
        fs::read_to_string(cache.join(".tuf/endpoints"))?,
        format!(
            "{0}metadata/ {0}targets/\n{1}metadata/ {1}targets/\n{2}metadata/ {2}targets/\n",
            url(&corrupt),
            url(&missing),
            url(&replica)
        )
    );
    // Payload fetches use the recorded order and fail over the same way.
    create_image(
        &fixture.root,
        &cache,
        "canopa",
        &fixture.trust,
        "x86_64",
        BTreeMap::new(),
    )?;
    let install = plan(
        &fixture.root,
        Request::Install {
            packages: vec!["desktop/compositor".into()],
        },
    )?;
    fetch_plan(&fixture.root, &install)?;
    apply(&fixture.root, &install)?;
    assert_eq!(fs::read_to_string(fixture.root.join(COMPOSITOR))?, content);

    // When every mirror fails, the verification failure is reported, not the outage.
    let error = sync(&work.join("failed-cache"), &[&missing, &corrupt], false).unwrap_err();
    let message = format!("{error:#}");
    assert!(message.contains("all 2 mirrors tried"), "{message}");
    assert!(message.contains(&url(&corrupt)), "{message}");

    // A mirror that is merely behind counts as an outage when other mirrors
    // were tried too, so it never turns an outage into a security failure.
    let newer = work.join("newer");
    fixture.sign_release(&newer, 2, fresh, &anchor, &tuf_key)?;
    let behind = work.join("behind-cache");
    sync(&behind, &[&newer], true)?;
    let message = format!(
        "{:#}",
        sync(&behind, &[&missing, &corrupt], true).unwrap_err()
    );
    assert!(
        message.contains(&url(&missing)) && !message.contains(&url(&corrupt)),
        "{message}"
    );
    let message = format!(
        "{:#}",
        sync(&behind, &[&corrupt, &missing], true).unwrap_err()
    );
    assert!(
        message.contains("the mirror is behind the trusted metadata"),
        "{message}"
    );
    // When every mirror serves older metadata, alone or together, it is a rollback.
    let stale = work.join("stale");
    fixture.sign_release(&stale, 1, fresh, &anchor, &tuf_key)?;
    for mirrors in [
        &[corrupt.as_path()][..],
        &[corrupt.as_path(), stale.as_path()][..],
    ] {
        let error = sync(&behind, mirrors, true).unwrap_err();
        assert!(
            error.chain().any(|cause| matches!(
                cause.downcast_ref::<TufError>(),
                Some(TufError::OlderMetadata { .. })
            )) && !format!("{error:#}").contains("behind the trusted metadata"),
            "{error:#}"
        );
    }

    // A newer release under a rotated root moves the replica ahead. The
    // stale mirror's timestamp is signed by the retired key, so the client
    // rejects it and fails over to the replica.
    let next_anchor = work.join("next-root.json");
    let next_key = work.join("next-key.der");
    sign_root(&next_anchor, &next_key, Some(&tuf_key))?;
    fs::remove_dir_all(&replica)?;
    fixture.sign_release(&replica, 2, fresh, &next_anchor, &next_key)?;
    sync(&cache, &[&replica], true)?;
    sync(&cache, &[&corrupt, &replica], true)?;
    let root: serde_json::Value =
        serde_json::from_slice(&fs::read(cache.join(".tuf/trusted/root.json"))?)?;
    assert_eq!(root["signed"]["version"], 2);
    let error = sync(&cache, &[&corrupt], true).unwrap_err();
    assert!(
        format!("{error:#}").contains("Signature threshold of 1 not met for role timestamp"),
        "{error:#}"
    );
    Ok(())
}

#[test]
fn tuf_cache_rejects_corruption_replay_and_expiry() -> Result<()> {
    let f = Fixture::new()?;
    let work = f.dir.path();
    let anchor = work.join("root.json");
    let tuf_key = work.join("tuf-key.der");
    sign_root(&anchor, &tuf_key, None)?;
    let first = work.join("first");
    let second = work.join("second");
    let expired = work.join("expired");
    let fresh = Timestamp::now().checked_add(jiff::Span::new().hours(24))?;
    let cache = work.join("cache");
    let refresh = |mirror: &Path| {
        let metadata = Url::from_directory_path(mirror.join("metadata")).unwrap();
        let targets = Url::from_directory_path(mirror.join("targets")).unwrap();
        mirror_release::sync(
            &cache,
            &anchor,
            metadata.as_str(),
            targets.as_str(),
            "canopa",
            &f.trust,
        )
    };

    f.package(
        "desktop/compositor",
        "1.0.0-0",
        f.file(COMPOSITOR, "old", "0755", "")?,
    )?;
    f.sign_release(&first, 1, fresh, &anchor, &tuf_key)?;
    let initial = refresh(&first)?;
    create_image(
        &f.root,
        &cache,
        "canopa",
        &f.trust,
        "x86_64",
        BTreeMap::new(),
    )?;
    let install = plan(
        &f.root,
        Request::Install {
            packages: vec!["desktop/compositor".to_owned()],
        },
    )?;

    f.package(
        "desktop/compositor",
        "2.0.0-0",
        f.file(COMPOSITOR, "new", "0755", "")?,
    )?;
    let (id, envelope) = attach_evidence(&f, &initial, &Fixture::new()?)?;
    f.sign_release(&second, 2, fresh, &anchor, &tuf_key)?;
    let blob = digest(b"new");
    let target = served_target_for_blob(&second, &blob)?;
    let saved_blob_target = corrupt_same_length(&target)?;
    let corrupt = refresh(&second).unwrap_err();
    assert!(
        format!("{corrupt:#}").contains("Hash mismatch"),
        "{corrupt:#}"
    );
    assert_eq!(fs::read_to_string(cache.join("current"))?.trim(), initial);
    assert!(!cache.join("blobs").join(&blob).exists());

    let replay = refresh(&first).unwrap_err();
    assert!(
        matches!(
            replay.downcast_ref::<TufError>(),
            Some(TufError::OlderMetadata {
                role: RoleType::Timestamp,
                current_version: 2,
                new_version: 1,
                ..
            })
        ),
        "{replay:#}"
    );
    assert_eq!(fs::read_to_string(cache.join("current"))?.trim(), initial);

    fs::write(&target, &saved_blob_target)?;
    let hash = digest(&envelope);
    let _ = fs::remove_file(cache.join("attestations").join(&hash));
    let evidence =
        served_target_for_object(&second, mirror_release::ObjectKind::Attestations, &hash)?;
    let saved_evidence_target = corrupt_same_length(&evidence)?;
    let corrupt = refresh(&second).unwrap_err();
    assert!(
        format!("{corrupt:#}").contains("Hash mismatch")
            || format!("{corrupt:#}").contains("attestations/"),
        "{corrupt:#}"
    );
    assert_eq!(fs::read_to_string(cache.join("current"))?.trim(), initial);
    fs::write(&evidence, &saved_evidence_target)?;
    let upgraded = refresh(&second)?;
    assert_ne!(upgraded, initial);
    assert_eq!(refresh(&second)?, upgraded);

    // A failed repair leaves the cache untouched. Correct targets can replace
    // locally corrupted content even when the release pointer stays the same.
    let cached_blob = cache.join("blobs").join(&blob);
    fs::write(&cached_blob, b"bad")?;
    fs::write(&target, vec![b'!'; saved_blob_target.len()])?;
    let corrupt = refresh(&second).unwrap_err();
    assert!(format!("{corrupt:#}").contains("Hash mismatch"));
    assert_eq!(fs::read(&cached_blob)?, b"bad");
    assert_eq!(fs::read_to_string(cache.join("current"))?.trim(), upgraded);
    fs::write(&target, &saved_blob_target)?;
    let cached_catalog = cache.join("catalogs").join(&upgraded);
    fs::write(&cached_catalog, b"truncated catalog")?;
    assert_eq!(refresh(&second)?, upgraded);
    assert_eq!(fs::read(&cached_blob)?, b"new");
    assert_eq!(digest(&fs::read(&cached_catalog)?), upgraded);
    assert_eq!(read_attestation(&cache, "canopa", &f.trust, &id)?, envelope);

    // The earlier plan still pins a verified catalog after the cache advances.
    apply(&f.root, &install)?;
    assert_eq!(fs::read_to_string(f.root.join(COMPOSITOR))?, "old");
    apply(&f.root, &plan(&f.root, Request::Update)?)?;
    assert_eq!(fs::read_to_string(f.root.join(COMPOSITOR))?, "new");
    assert!(verify(&f.root)?.iter().all(|finding| !finding.is_error));

    let past = Timestamp::now().checked_sub(jiff::Span::new().hours(24))?;
    f.sign_release(&expired, 3, past, &anchor, &tuf_key)?;
    let freeze = refresh(&expired).unwrap_err();
    assert!(
        matches!(
            freeze.downcast_ref::<TufError>(),
            Some(TufError::ExpiredMetadata { .. })
        ),
        "{freeze:#}"
    );
    assert_eq!(fs::read_to_string(cache.join("current"))?.trim(), upgraded);
    assert!(publish(&cache, &f.proto, &f.recipe, &f.private).is_err());

    let rotated = work.join("rotated");
    let next_root = work.join("next-root.json");
    let next_key = work.join("next-key.der");
    sign_root(&next_root, &next_key, Some(&tuf_key))?;
    f.sign_release(&rotated, 3, fresh, &next_root, &next_key)?;
    let timestamp = rotated.join("metadata/timestamp.json");
    let timestamp_bytes = fs::read(&timestamp)?;
    fs::remove_file(&timestamp)?;
    assert!(refresh(&rotated).is_err());
    assert!(refresh(&second).is_err()); // Old timestamp key was revoked.
    fs::remove_file(rotated.join("metadata/2.root.json"))?;
    fs::write(&timestamp, timestamp_bytes)?;
    assert_eq!(refresh(&rotated)?, upgraded); // The client retained the rotated root.

    let origin = cache.join(".tuf/origin");
    let current = fs::read(cache.join("current"))?;
    let checkpoint = fs::read(cache.join(".tuf/trusted/timestamp.json"))?;
    let record = fs::read_to_string(&origin)?;
    let unversioned = record.strip_prefix("cps mirror cache v2\n").unwrap();
    let wrong_version = record.replacen("v2", "v1", 1);
    for invalid in [unversioned, &wrong_version] {
        fs::write(&origin, invalid)?;
        let error = refresh(&rotated).unwrap_err();
        assert!(format!("{error:#}").contains("unsupported TUF cache format"));
        let error = mirror_release::prune_payloads(
            &cache,
            "canopa",
            &f.trust,
            mirror_release::CacheRetention::default(),
            true,
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("unsupported TUF cache format"));
        assert_eq!(fs::read_to_string(&origin)?, invalid);
        assert_eq!(fs::read(cache.join("current"))?, current);
        assert_eq!(
            fs::read(cache.join(".tuf/trusted/timestamp.json"))?,
            checkpoint
        );
    }
    fs::remove_file(&origin)?;
    let error = refresh(&rotated).unwrap_err();
    assert!(format!("{error:#}").contains("missing its trust configuration"));
    assert!(!origin.exists());
    fs::write(&origin, record)?;
    assert_eq!(refresh(&rotated)?, upgraded);
    Ok(())
}

#[test]
fn expired_trust_roots_stop_mirror_sync_and_deferral() -> Result<()> {
    let defer = mirror_release::RefreshPolicy {
        defer_unavailable_hours: Some(24),
    };
    let f = Fixture::new()?;
    let expires = crate::clock::now()
        .checked_add(jiff::Span::new().hours(1))?
        .round(jiff::Unit::Second)?;
    fs::remove_dir_all(f.repo.join("trust"))?;
    fs::copy(
        crate::init_trust(&f.repo, "canopa", &f.private, Some(&expires.to_string()))?,
        &f.trust,
    )?;
    let work = f.dir.path().to_owned();
    let anchor = work.join("root.json");
    let tuf_key = work.join("tuf-key.der");
    sign_root(&anchor, &tuf_key, None)?;
    let fresh = Timestamp::now().checked_add(jiff::Span::new().hours(24))?;
    for (version, mirror) in [(1, "first"), (2, "second")] {
        f.package(
            "desktop/compositor",
            &format!("{version}.0.0-0"),
            String::new(),
        )?;
        f.sign_release(&work.join(mirror), version, fresh, &anchor, &tuf_key)?;
    }
    let cache = work.join("cache");
    let mirror = work.join("first");
    let first = mirror_release::sync(
        &cache,
        &anchor,
        Url::from_directory_path(mirror.join("metadata"))
            .unwrap()
            .as_str(),
        Url::from_directory_path(mirror.join("targets"))
            .unwrap()
            .as_str(),
        "canopa",
        &f.trust,
    )?;
    fs::write(
        cache.join(".tuf/refreshed"),
        format!("{}\n", crate::clock::now().as_second()),
    )?;
    let publisher = crate::image::Publisher {
        name: "canopa".to_owned(),
        repo: cache.clone(),
        key: fs::read(&f.trust)?,
        track: Default::default(),
        build_trust: None,
    };
    let state = mirror_release::check_deferral(&publisher, defer, "unavailable")?;
    assert_eq!(state.trust_root_expires, Some(expires.to_string()));
    assert!(!state.beyond_policy);
    // Two hours later the trust root has expired, while the cache is still
    // younger than the 24-hour deferral policy.
    crate::clock::advance(jiff::SignedDuration::from_hours(2));
    let cache = &publisher.repo;

    // The second release is validly signed for TUF, but its catalog's trust
    // root has expired. It must not become current or the rollback anchor.
    let mirror = work.join("second");
    let error = mirror_release::sync(
        cache,
        &anchor,
        Url::from_directory_path(mirror.join("metadata"))
            .unwrap()
            .as_str(),
        Url::from_directory_path(mirror.join("targets"))
            .unwrap()
            .as_str(),
        "canopa",
        &f.trust,
    )
    .unwrap_err();
    assert!(format!("{error:#}").contains("expired"), "{error:#}");
    assert_eq!(fs::read_to_string(cache.join("current"))?.trim(), first);
    assert_eq!(
        fs::read_to_string(cache.join(".tuf/catalog"))?.trim(),
        first
    );

    // An outage cannot extend use of the cached catalog past its trust root.
    let error = mirror_release::check_deferral(&publisher, defer, "unavailable").unwrap_err();
    assert!(format!("{error:#}").contains("expired at"), "{error:#}");
    let report = mirror_release::freshness(&publisher, defer)?;
    assert!(report.beyond_policy);
    Ok(())
}

#[test]
fn tuf_cache_remembers_a_newer_publisher_catalog_after_a_failed_download() -> Result<()> {
    let f = Fixture::new()?;
    let work = f.dir.path();
    let anchor = work.join("root.json");
    let tuf_key = work.join("tuf-key.der");
    sign_root(&anchor, &tuf_key, None)?;
    let fresh = Timestamp::now().checked_add(jiff::Span::new().hours(24))?;
    let cache = work.join("cache");
    let refresh = |name: &str| {
        let mirror = work.join(name);
        let metadata = Url::from_directory_path(mirror.join("metadata")).unwrap();
        let targets = Url::from_directory_path(mirror.join("targets")).unwrap();
        mirror_release::sync(
            &cache,
            &anchor,
            metadata.as_str(),
            targets.as_str(),
            "canopa",
            &f.trust,
        )
    };
    let sign =
        |name: &str, version| f.sign_release(&work.join(name), version, fresh, &anchor, &tuf_key);

    f.package(
        "desktop/compositor",
        "1.0.0-0",
        f.file(COMPOSITOR, "old", "0755", "")?,
    )?;
    let current = f.repo.join("current");
    let first = fs::read_to_string(&current)?;
    sign("first", 1)?;
    sign("replay", 3)?; // Fresh TUF metadata, original CPS publisher catalog.

    f.package("test/fork", "1.0.0-0", String::new())?;
    sign("fork", 4)?; // A different publisher-signed catalog at sequence 2.
    fs::write(&current, &first)?;
    f.package(
        "desktop/compositor",
        "2.0.0-0",
        f.file(COMPOSITOR, "new", "0755", "")?,
    )?;
    let second = fs::read_to_string(&current)?;
    publish(&f.repo, &f.proto, &f.recipe, &f.private)?;
    assert_eq!(fs::read_to_string(&current)?, second);
    sign("second", 2)?;

    assert_eq!(refresh("first")?, first.trim());
    let checkpoint = cache.join(".tuf/catalog");
    fs::remove_file(&checkpoint)?;
    let error = refresh("second").unwrap_err();
    assert!(format!("{error:#}").contains("missing its publisher catalog checkpoint"));
    assert!(!checkpoint.exists());
    fs::write(&checkpoint, &first)?;
    let blob = digest(b"new");
    let _ = corrupt_same_length(&served_target_for_blob(&work.join("second"), &blob)?)?;
    let corrupt = refresh("second").unwrap_err();
    assert!(format!("{corrupt:#}").contains("Hash mismatch"));
    assert_eq!(fs::read_to_string(&checkpoint)?, second);
    assert_eq!(fs::read_to_string(cache.join("current"))?, first);

    for rejected in ["replay", "fork"] {
        let error = refresh(rejected).unwrap_err();
        assert!(error.to_string().contains("catalog rollback or fork"));
        assert_eq!(fs::read_to_string(&checkpoint)?, second);
        assert_eq!(fs::read_to_string(cache.join("current"))?, first);
    }

    sign("restored", 5)?;
    assert_eq!(refresh("restored")?, second.trim());
    assert_eq!(refresh("restored")?, second.trim());
    assert_eq!(fs::read_to_string(cache.join("current"))?, second);
    Ok(())
}

#[test]
fn tuf_cache_survives_trust_root_rotation() -> Result<()> {
    let f = Fixture::new()?;
    let rotated_key = Fixture::new()?;
    let work = f.dir.path();
    let anchor = work.join("root.json");
    let tuf_key = work.join("tuf-key.der");
    sign_root(&anchor, &tuf_key, None)?;
    let fresh = Timestamp::now().checked_add(jiff::Span::new().hours(24))?;
    let cache = work.join("cache");
    let refresh = |name: &str, trust: &Path| {
        let mirror = work.join(name);
        let metadata = Url::from_directory_path(mirror.join("metadata")).unwrap();
        let targets = Url::from_directory_path(mirror.join("targets")).unwrap();
        mirror_release::sync(
            &cache,
            &anchor,
            metadata.as_str(),
            targets.as_str(),
            "canopa",
            trust,
        )
    };

    f.package(
        "desktop/compositor",
        "1.0.0-0",
        f.file(COMPOSITOR, "old", "0755", "")?,
    )?;
    let first = fs::read_to_string(f.repo.join("current"))?;
    f.sign_release(&work.join("first"), 1, fresh, &anchor, &tuf_key)?;
    assert_eq!(refresh("first", &f.trust)?, first.trim());

    let rotated = rotate_catalog_key(&f.repo, "canopa", first.trim(), &f.private, &rotated_key)?;
    fs::write(f.repo.join("current"), format!("{rotated}\n"))?;
    f.sign_release(&work.join("rotated"), 2, fresh, &anchor, &tuf_key)?;
    assert_eq!(refresh("rotated", &f.trust)?, rotated);
    // Applying that catalog advances an image's pin to the rotated trust
    // root, and later refreshes present the advanced pin to the same cache.
    assert_eq!(refresh("rotated", &f.repo.join("trust/2.json"))?, rotated);

    let foreign = Fixture::new()?;
    let error = refresh("rotated", &foreign.trust).unwrap_err();
    assert!(format!("{error:#}").contains("different trust root or publisher"));
    Ok(())
}

#[test]
fn tuf_delta_fetch_reconstructs_from_installed_files_and_falls_back() -> Result<()> {
    let f = Fixture::new()?;
    let work = f.dir.path();
    let anchor = work.join("root.json");
    let key = work.join("tuf-key.der");
    let cache = work.join("cache");
    let second_image = work.join("fallback-image");
    let fresh = Timestamp::now().checked_add(jiff::Span::new().hours(24))?;
    sign_root(&anchor, &key, None)?;
    let old = "old data in a binary file\n".repeat(4096);
    let new = format!("inserted prefix!{old}");
    let old_hash = digest(old.as_bytes());
    let new_hash = digest(new.as_bytes());
    f.package(
        "desktop/compositor",
        "1.0.0-0",
        f.file(COMPOSITOR, &old, "0755", "")?,
    )?;
    let previous = fs::read_to_string(f.repo.join("current"))?
        .trim()
        .to_owned();
    let mirror = work.join("base-mirror");
    f.sign_release(&mirror, 1, fresh, &anchor, &key)?;
    let sync = |mirror: &Path| -> Result<String> {
        let metadata = Url::from_directory_path(mirror.join("metadata")).unwrap();
        let targets = Url::from_directory_path(mirror.join("targets")).unwrap();
        mirror_release::sync_index(
            &cache,
            &anchor,
            metadata.as_str(),
            targets.as_str(),
            "canopa",
            &f.trust,
        )
    };
    sync(&mirror)?;
    for root in [&f.root, &second_image] {
        create_image(root, &cache, "canopa", &f.trust, "x86_64", BTreeMap::new())?;
        let install = plan(
            root,
            Request::Install {
                packages: vec!["desktop/compositor".into()],
            },
        )?;
        fetch_plan(root, &install)?;
        apply(root, &install)?;
    }
    fs::remove_file(cache.join("blobs").join(&old_hash))?;
    f.package(
        "desktop/compositor",
        "2.0.0-0",
        f.file(COMPOSITOR, &new, "0755", "")?,
    )?;
    let export = work.join("delta-export");
    mirror_release::export_with_deltas(
        &f.repo,
        "canopa",
        &f.trust,
        &export,
        &[],
        false,
        &[previous],
    )?;
    let delta_name = format!("payload-delta-v1-{old_hash}-{new_hash}");
    let mut patch = fs::read(export.join(&delta_name))?;
    assert!(patch.len() < new.len() / 8);
    let updated = work.join("updated-mirror");
    sign_export(&export, &updated, 2, fresh, &anchor, &key)?;
    fs::remove_file(served_target_for_blob(&updated, &new_hash)?)?;
    sync(&updated)?;
    let upgrade = plan(&f.root, Request::Update)?;
    fetch_plan(&f.root, &upgrade)?;
    apply(&f.root, &upgrade)?;
    assert_eq!(fs::read_to_string(f.root.join(COMPOSITOR))?, new);

    // The second patch is valid TUF data and produces the right length, but
    // it reconstructs different bytes. CPS must reject it before publishing.
    fs::remove_file(cache.join("blobs").join(&new_hash))?;
    let literal = patch
        .windows(b"inserted prefix!".len())
        .position(|bytes| bytes == b"inserted prefix!")
        .expect("inserted literal");
    patch[literal] ^= 1;
    tamper_export_standalone(&export, &delta_name, &patch)?;
    let fallback = work.join("fallback-mirror");
    sign_export(&export, &fallback, 3, fresh, &anchor, &key)?;
    let full = served_target_for_blob(&fallback, &new_hash)?;
    let offline = work.join("full-offline");
    fs::rename(&full, &offline)?;
    sync(&fallback)?;
    let upgrade = plan(&second_image, Request::Update)?;
    assert!(fetch_plan(&second_image, &upgrade).is_err());
    assert!(!cache.join("blobs").join(&new_hash).exists());
    assert_eq!(fs::read_to_string(second_image.join(COMPOSITOR))?, old);
    fs::rename(&offline, &full)?;
    fetch_plan(&second_image, &upgrade)?;
    apply(&second_image, &upgrade)?;
    assert_eq!(fs::read_to_string(second_image.join(COMPOSITOR))?, new);
    Ok(())
}

#[test]
fn tuf_delta_fetch_upgrades_files_larger_than_64_mib() -> Result<()> {
    use std::{fs::File, os::unix::fs::FileExt};

    let f = Fixture::new()?;
    let work = f.dir.path();
    let size = 65 * 1024 * 1024;
    let action = f.file(COMPOSITOR, "base", "0755", "")?;
    let path = f.proto.join(COMPOSITOR);
    fs::OpenOptions::new()
        .write(true)
        .open(&path)?
        .set_len(size)?;
    let old_hash = crate::model::digest_reader(File::open(&path)?)?;
    f.package("desktop/compositor", "1.0.0-0", action.clone())?;
    let previous = fs::read_to_string(f.repo.join("current"))?
        .trim()
        .to_owned();
    f.create()?;
    let install = plan(
        &f.root,
        Request::Install {
            packages: vec!["desktop/compositor".into()],
        },
    )?;
    apply(&f.root, &install)?;

    let file = fs::OpenOptions::new().write(true).open(&path)?;
    file.write_all_at(b"updated bytes", size / 2)?;
    let new_hash = crate::model::digest_reader(File::open(&path)?)?;
    f.package("desktop/compositor", "2.0.0-0", action)?;

    let export = work.join("export");
    mirror_release::export_with_deltas(
        &f.repo,
        "canopa",
        &f.trust,
        &export,
        &[],
        false,
        &[previous],
    )?;
    let delta_name = format!("payload-delta-v1-{old_hash}-{new_hash}");
    assert!(fs::metadata(export.join(delta_name))?.len() < 1024);
    let anchor = work.join("root.json");
    let key = work.join("tuf-key.der");
    let mirror = work.join("mirror");
    let cache = work.join("cache");
    let fresh = Timestamp::now().checked_add(jiff::Span::new().hours(24))?;
    sign_root(&anchor, &key, None)?;
    sign_export(&export, &mirror, 1, fresh, &anchor, &key)?;
    fs::remove_file(signed_compressed_payload(&export, &mirror, &new_hash)?)?;
    let metadata = Url::from_directory_path(mirror.join("metadata")).unwrap();
    let targets = Url::from_directory_path(mirror.join("targets")).unwrap();
    mirror_release::sync_index(
        &cache,
        &anchor,
        metadata.as_str(),
        targets.as_str(),
        "canopa",
        &f.trust,
    )?;
    crate::set_publisher_repositories(&f.root, &[("canopa".to_owned(), cache)])?;
    let upgrade = plan(&f.root, Request::Update)?;
    fetch_plan(&f.root, &upgrade)?;
    apply(&f.root, &upgrade)?;
    assert_eq!(
        crate::model::digest_reader(File::open(f.root.join(COMPOSITOR))?)?,
        new_hash
    );
    Ok(())
}

#[test]
fn web_root_exports_reuse_only_intact_served_files() -> Result<()> {
    let f = Fixture::new()?;
    let work = f.dir.path();
    // Make `program` > 512 KiB so the export exercises both standalone
    // compressed payloads, standalone small payloads, and packed metadata.
    let program = "compressible data\n".repeat(35_000);
    let file_names = |directory: &Path| -> Result<BTreeSet<String>> {
        fs::read_dir(directory)?
            .map(|entry| Ok(entry?.file_name().into_string().unwrap()))
            .collect()
    };
    f.package(
        "desktop/compositor",
        "1.0.0-0",
        f.file(COMPOSITOR, &program, "0755", "")? + &f.file(MANPAGE, "short", "0644", "")?,
    )?;
    let export = work.join("export");
    mirror_release::export(&f.repo, "canopa", &f.trust, &export)?;
    let targets = work.join("targets");
    let record = work.join("served.json");
    let export_again = |name: &str| -> Result<BTreeSet<String>> {
        let output = work.join(name);
        let served =
            mirror_release::Served::read(&targets, mirror_release::Verified::read(&record))?;
        let (_, checked) =
            mirror_release::export_for_web_root(&f.repo, "canopa", &f.trust, &output, &[], served)?;
        // Whatever is served, it and the export have the same files together.
        let mut reused = BTreeSet::new();
        for target in file_names(&export)? {
            let path = checked
                .get(&target)
                .and_then(|target| target.served.as_ref())
                .map(|(path, _)| path.clone());
            let bytes = fs::read(path.as_deref().unwrap_or(&output.join(&target)))?;
            assert_eq!(bytes, fs::read(export.join(&target))?);
            if let Some(checked) = checked.get(&target) {
                assert_eq!(checked.sha256, digest(&bytes));
                assert_eq!(checked.length, bytes.len() as u64);
            }
            if path.is_some() {
                assert!(!output.join(&target).exists());
                reused.insert(target);
            }
        }
        Ok(reused)
    };
    let reuse = |name: &str, change: &dyn Fn(&mut Vec<u8>)| -> Result<BTreeSet<String>> {
        if targets.exists() {
            fs::remove_dir_all(&targets)?;
        }
        fs::create_dir(&targets)?;
        for target in file_names(&export)? {
            let mut bytes = fs::read(export.join(&target))?;
            change(&mut bytes);
            fs::write(targets.join(format!("{}.{target}", digest(&bytes))), bytes)?;
        }
        export_again(name)
    };

    // Everything but the files each export writes itself.
    let mut objects = file_names(&export)?;
    for own in [
        "current",
        "publisher",
        "trust-root.json",
        mirror_release::INDEX_TARGET,
    ] {
        assert!(objects.remove(own));
    }
    assert!(objects.contains(&format!("blobs-{}.zst", digest(program.as_bytes()))));
    assert!(objects.contains(&format!("blobs-{}", digest(b"short"))));
    assert_eq!(reuse("intact", &|_| {})?, objects);
    // A record vouches for the file it was made for, not for a later one.
    let stamps = file_names(&targets)?
        .into_iter()
        .map(|name| {
            let metadata = fs::metadata(targets.join(&name))?;
            Ok((name, mirror_release::Stamp::of(&metadata)))
        })
        .collect::<Result<Vec<_>>>()?;
    mirror_release::Verified::record(&record, &targets, stamps.clone(), [])?;
    assert_eq!(export_again("recorded")?, objects);
    let payload = format!("blobs-{}", digest(b"short"));
    let path = targets.join(format!("{}.{payload}", digest(b"short")));
    fs::write(&path, b"shorT")?;
    let mut others = objects.clone();
    others.remove(&payload);
    assert_eq!(export_again("changed")?, others);
    // Nor does it take in a file that changed between the check and the record.
    mirror_release::Verified::record(&record, &targets, [], stamps)?;
    assert_eq!(export_again("changed-before-the-record")?, others);
    let damaged = reuse("damaged", &|bytes| {
        if let Some(byte) = bytes.last_mut() {
            *byte ^= 1;
        }
    })?;
    assert_eq!(damaged, BTreeSet::new());
    assert_eq!(
        reuse("truncated", &|bytes| bytes
            .truncate(bytes.len().saturating_sub(1)))?,
        BTreeSet::new()
    );
    Ok(())
}

#[test]
fn tuf_full_sync_checks_compressed_payloads_before_caching() -> Result<()> {
    let f = Fixture::new()?;
    let work = f.dir.path();
    let anchor = work.join("root.json");
    let key = work.join("tuf-key.der");
    let export = work.join("export");
    let cache = work.join("cache");
    let fresh = Timestamp::now().checked_add(jiff::Span::new().hours(24))?;
    sign_root(&anchor, &key, None)?;
    let program = "compressible data\n".repeat(160_000);
    let hash = digest(program.as_bytes());
    let small_hash = digest(b"short");
    f.package(
        "desktop/compositor",
        "1.0.0-0",
        f.file(COMPOSITOR, &program, "0755", "")? + &f.file(MANPAGE, "short", "0644", "")?,
    )?;
    let catalog = mirror_release::export(&f.repo, "canopa", &f.trust, &export)?;
    assert!(!export.join(format!("blobs-{hash}")).exists());
    assert!(!export.join(format!("blobs-{small_hash}.zst")).exists());
    assert_eq!(
        fs::read(export.join(format!("blobs-{small_hash}")))?,
        b"short"
    );
    let compressed_target = export.join(format!("blobs-{hash}.zst"));
    let compressed = fs::read(&compressed_target)?;
    assert!(compressed.len() < program.len() / 10);

    let sync = |mirror: &Path| {
        let metadata = Url::from_directory_path(mirror.join("metadata")).unwrap();
        let targets = Url::from_directory_path(mirror.join("targets")).unwrap();
        mirror_release::sync(
            &cache,
            &anchor,
            metadata.as_str(),
            targets.as_str(),
            "canopa",
            &f.trust,
        )
    };
    let good = work.join("good");
    sign_export(&export, &good, 1, fresh, &anchor, &key)?;
    let signed_target = signed_compressed_payload(&export, &good, &hash)?;
    let cached = cache.join("blobs").join(&hash);
    let mut damaged = compressed.clone();
    damaged[0] ^= 1;
    fs::write(&signed_target, damaged)?;
    let error = sync(&good).unwrap_err();
    assert!(format!("{error:#}").contains("Hash mismatch"), "{error:#}");
    assert!(!cached.exists());
    fs::write(&signed_target, &compressed)?;
    assert_eq!(sync(&good)?, catalog);
    assert_eq!(fs::read(&cached)?, program.as_bytes());
    assert_eq!(fs::read(cache.join("blobs").join(small_hash))?, b"short");

    // These compressed targets have valid TUF signatures. The manifest still
    // controls which bytes may be written to the cache.
    fs::write(&cached, b"damaged")?;
    let wrong = vec![b'x'; program.len()];
    let too_long = vec![b'x'; program.len() + 1];
    let compressed_name = format!("blobs-{hash}.zst");
    for (version, name, bytes, expected) in [
        (
            2,
            "wrong",
            zstd::stream::encode_all(wrong.as_slice(), 3)?,
            "decompressed payload digest mismatch",
        ),
        (
            3,
            "oversized",
            zstd::stream::encode_all(too_long.as_slice(), 3)?,
            "decompressed payload length mismatch",
        ),
        (
            4,
            "truncated",
            compressed[..compressed.len() - 1].to_vec(),
            "decoding",
        ),
    ] {
        tamper_export_standalone(&export, &compressed_name, &bytes)?;
        let mirror = work.join(name);
        sign_export(&export, &mirror, version, fresh, &anchor, &key)?;
        let error = sync(&mirror).unwrap_err();
        assert!(format!("{error:#}").contains(expected), "{error:#}");
        assert_eq!(fs::read(&cached)?, b"damaged");
    }

    tamper_export_standalone(&export, &compressed_name, &compressed)?;
    let repaired = work.join("repaired");
    sign_export(&export, &repaired, 5, fresh, &anchor, &key)?;
    assert_eq!(sync(&repaired)?, catalog);
    assert_eq!(fs::read(&cached)?, program.as_bytes());
    Ok(())
}

/// Downloads are flushed once at the end, so a power loss before that can
/// leave damaged files under their final names.
#[test]
fn an_interrupted_sync_leaves_nothing_the_next_one_trusts() -> Result<()> {
    let f = Fixture::new()?;
    let work = f.dir.path();
    let (anchor, key) = (work.join("root.json"), work.join("tuf-key.der"));
    let (export, mirror) = (work.join("export"), work.join("mirror"));
    let cache = work.join("cache");
    let fresh = Timestamp::now().checked_add(jiff::Span::new().hours(24))?;
    sign_root(&anchor, &key, None)?;
    let program = "compressible data\n".repeat(1_000);
    f.package(
        "desktop/compositor",
        "1.0.0-0",
        f.file(COMPOSITOR, &program, "0755", "")? + &f.file(MANPAGE, "short", "0644", "")?,
    )?;
    let catalog = mirror_release::export(&f.repo, "canopa", &f.trust, &export)?;
    sign_export(&export, &mirror, 1, fresh, &anchor, &key)?;
    let sync = || {
        let metadata = Url::from_directory_path(mirror.join("metadata")).unwrap();
        let targets = Url::from_directory_path(mirror.join("targets")).unwrap();
        mirror_release::sync(
            &cache,
            &anchor,
            metadata.as_str(),
            targets.as_str(),
            "canopa",
            &f.trust,
        )
    };
    let missing = served_target_for_blob(&mirror, &digest(program.as_bytes()))?;
    let aside = work.join("aside");
    fs::rename(&missing, &aside)?;
    sync().unwrap_err();
    assert!(!cache.join("current").exists());
    let mut damaged = 0;
    for kind in ["manifests", "catalog-shards", "blobs"] {
        for entry in fs::read_dir(cache.join(kind))? {
            fs::File::create(entry?.path())?;
            damaged += 1;
        }
    }
    assert!(damaged >= 2, "{damaged}");

    fs::rename(&aside, &missing)?;
    assert_eq!(sync()?, catalog);
    for kind in ["manifests", "catalog-shards", "blobs"] {
        for entry in fs::read_dir(cache.join(kind))? {
            let entry = entry?;
            assert_eq!(
                digest(&fs::read(entry.path())?),
                entry.file_name().to_str().unwrap()
            );
        }
    }
    Ok(())
}

#[test]
fn a_sync_downloads_each_targets_role_once() -> Result<()> {
    let f = Fixture::new()?;
    let work = f.dir.path();
    let (anchor, key) = (work.join("root.json"), work.join("tuf-key.der"));
    let (export, mirror) = (work.join("export"), work.join("mirror"));
    let cache = work.join("cache");
    let fresh = Timestamp::now().checked_add(jiff::Span::new().hours(24))?;
    sign_root(&anchor, &key, None)?;
    f.package(
        "desktop/compositor",
        "1.0.0-0",
        f.file(COMPOSITOR, "program", "0755", "")?,
    )?;
    let catalog = mirror_release::export(&f.repo, "canopa", &f.trust, &export)?;
    sign_export(&export, &mirror, 1, fresh, &anchor, &key)?;
    let sync = || {
        let metadata = Url::from_directory_path(mirror.join("metadata")).unwrap();
        let targets = Url::from_directory_path(mirror.join("targets")).unwrap();
        mirror_release::sync_index(
            &cache,
            &anchor,
            metadata.as_str(),
            targets.as_str(),
            "canopa",
            &f.trust,
        )
    };
    assert_eq!(sync()?, catalog);
    let role = mirror.join("metadata/1.targets.json");
    let aside = work.join("aside");
    fs::rename(&role, &aside)?;
    assert_eq!(sync()?, catalog);
    // A damaged saved role is downloaded again, never trusted. It stays until
    // a good one replaces it.
    let saved = cache.join(".tuf/roles/1.targets.json");
    fs::write(&saved, b"{}")?;
    sync().unwrap_err();
    assert_eq!(fs::read(&saved)?, b"{}");
    fs::rename(&aside, &role)?;
    assert_eq!(sync()?, catalog);
    assert_eq!(fs::read(&saved)?, fs::read(&role)?);
    Ok(())
}

#[test]
fn tuf_index_and_plan_fetch_support_offline_apply_and_repair() -> Result<()> {
    let f = Fixture::new()?;
    let extras = Fixture::new()?;
    let work = f.dir.path();
    let anchor = work.join("root.json");
    let tuf_key = work.join("tuf-key.der");
    sign_root(&anchor, &tuf_key, None)?;
    let mirror = work.join("mirror");
    let cache = work.join("cache");
    let extra_anchor = work.join("extras-root.json");
    let extra_tuf_key = work.join("extras-tuf-key.der");
    sign_root(&extra_anchor, &extra_tuf_key, None)?;
    let extra_mirror = work.join("extras-mirror");
    let extra_cache = work.join("extras-cache");
    let fresh = Timestamp::now().checked_add(jiff::Span::new().hours(24))?;

    extras.package_as(
        "extras",
        "library/libdisplay",
        "1.0.0-0",
        extras.file(LIBRARY, "library", "0644", "")?,
    )?;
    f.package(
        "desktop/compositor",
        "1.0.0-0",
        f.file(COMPOSITOR, "program", "0755", "")?
            + &f.file(MANPAGE, "documentation", "0644", "facet=\"doc.man\"")?
            + &dependency("require", "library/libdisplay", "1.0.0-0"),
    )?;
    // Keep `desktop/unused` larger than the pack threshold so its served
    // target is independent of `desktop/compositor` when deleted below.
    let unused_content = "unused\n".repeat(90_000);
    f.package(
        "desktop/unused",
        "1.0.0-0",
        f.file(PLUGIN, &unused_content, "0644", "")?,
    )?;
    f.sign_release(&mirror, 1, fresh, &anchor, &tuf_key)?;
    extras.sign_publisher_release(
        &extra_mirror,
        1,
        fresh,
        &extra_anchor,
        &extra_tuf_key,
        "extras",
    )?;
    let metadata = Url::from_directory_path(mirror.join("metadata")).unwrap();
    let targets = Url::from_directory_path(mirror.join("targets")).unwrap();
    let blob = |content: &[u8]| cache.join("blobs").join(digest(content));
    let target = |content: &[u8]| served_target_for_blob(&mirror, &digest(content));
    fs::remove_file(target(unused_content.as_bytes())?)?;
    let hash = mirror_release::sync_index(
        &cache,
        &anchor,
        metadata.as_str(),
        targets.as_str(),
        "canopa",
        &f.trust,
    )?;
    let extra_metadata = Url::from_directory_path(extra_mirror.join("metadata")).unwrap();
    let extra_targets = Url::from_directory_path(extra_mirror.join("targets")).unwrap();
    mirror_release::sync_index(
        &extra_cache,
        &extra_anchor,
        extra_metadata.as_str(),
        extra_targets.as_str(),
        "extras",
        &extras.trust,
    )?;
    assert_eq!(fs::read_dir(cache.join("blobs"))?.count(), 0);
    assert_eq!(fs::read_dir(extra_cache.join("blobs"))?.count(), 0);
    create_image(
        &f.root,
        &cache,
        "canopa",
        &f.trust,
        "x86_64",
        BTreeMap::from([("doc.man".into(), false)]),
    )?;
    crate::add_publisher(&f.root, "extras", &extra_cache, &extras.trust)?;
    let install = plan(
        &f.root,
        Request::Install {
            packages: vec!["desktop/compositor".to_owned()],
        },
    )?;
    assert!(apply(&f.root, &install).is_err());
    assert!(!f.root.join(COMPOSITOR).exists());

    let mut tampered = install.clone();
    tampered.writes.first_mut().unwrap().path = "usr/bin/other".to_owned();
    let error = fetch_plan(&f.root, &tampered).unwrap_err();
    assert!(error.to_string().contains("differs from the verified plan"));
    assert_eq!(fs::read_dir(cache.join("blobs"))?.count(), 0);

    let program_target = target(b"program")?;
    let saved_program_target = corrupt_same_length(&program_target)?;
    let error = fetch_plan(&f.root, &install).unwrap_err();
    assert!(format!("{error:#}").contains("Hash mismatch"));
    assert!(!blob(b"program").exists());
    assert!(!f.root.join(COMPOSITOR).exists());
    assert_eq!(fs::read_to_string(cache.join("current"))?.trim(), hash);
    fs::write(&program_target, &saved_program_target)?;
    assert_eq!(fetch_plan(&f.root, &install)?, 2);
    assert_eq!(fs::read_dir(cache.join("blobs"))?.count(), 1);
    assert_eq!(fs::read_dir(extra_cache.join("blobs"))?.count(), 1);
    assert!(!blob(unused_content.as_bytes()).exists());

    let offline = work.join("offline");
    let extra_offline = work.join("extras-offline");
    fs::rename(&mirror, &offline)?;
    fs::rename(&extra_mirror, &extra_offline)?;
    assert_eq!(fetch_plan(&f.root, &install)?, 2);
    apply(&f.root, &install)?;
    assert_eq!(fs::read(f.root.join(COMPOSITOR))?, b"program");
    assert_eq!(fs::read(f.root.join(LIBRARY))?, b"library");
    assert!(verify(&f.root)?.iter().all(|finding| !finding.is_error));

    fs::rename(&extra_offline, &extra_mirror)?;
    let replacement = work.join("extras-replacement");
    mirror_release::sync_index(
        &replacement,
        &extra_anchor,
        extra_metadata.as_str(),
        extra_targets.as_str(),
        "extras",
        &extras.trust,
    )?;
    fs::rename(&extra_cache, work.join("old-extras-cache"))?;
    crate::set_publisher_repositories(&f.root, &[("extras".to_owned(), replacement.clone())])?;
    let library = replacement.join("blobs").join(digest(b"library"));
    assert!(!library.exists());
    fs::write(f.root.join(LIBRARY), b"damaged")?;
    let repair = plan(&f.root, Request::Repair { packages: vec![] })?;
    assert_eq!(fetch_plan(&f.root, &repair)?, 1);
    assert_eq!(fs::read(library)?, b"library");
    fs::rename(&extra_mirror, &extra_offline)?;
    apply(&f.root, &repair)?;
    assert_eq!(fs::read(f.root.join(LIBRARY))?, b"library");
    assert!(verify(&f.root)?.iter().all(|finding| !finding.is_error));

    fs::rename(&offline, &mirror)?;
    let enable = plan(
        &f.root,
        Request::ChangeFacet {
            facets: BTreeMap::from([("doc.man".into(), None)]),
            with_dependencies: false,
        },
    )?;
    assert!(!f.root.join(MANPAGE).exists());
    assert!(!blob(b"documentation").exists());
    assert_eq!(fetch_plan(&f.root, &enable)?, 1);
    fs::rename(&mirror, &offline)?;
    apply(&f.root, &enable)?;
    assert_eq!(fs::read(f.root.join(MANPAGE))?, b"documentation");
    assert!(crate::verify_pristine(&f.root)?.is_empty());
    Ok(())
}

fn signed_compressed_payload(export: &Path, mirror: &Path, hash: &str) -> Result<PathBuf> {
    let name = format!("blobs-{hash}.zst");
    let compressed_hash = crate::model::digest_reader(fs::File::open(export.join(&name))?)?;
    Ok(mirror
        .join("targets")
        .join(format!("{compressed_hash}.{name}")))
}

#[test]
fn packed_payload_cache_installs_repairs_and_prunes_without_loose_blobs() -> Result<()> {
    let f = Fixture::new()?;
    let work = f.dir.path();
    let anchor = work.join("root.json");
    let key = work.join("tuf.der");
    sign_root(&anchor, &key, None)?;
    let fresh = Timestamp::now().checked_add(jiff::Span::new().hours(24))?;

    // A multi-file package packs its small blobs into a single payload pack.
    let v1_body = format!(
        "{}{}",
        f.file("usr/share/demo/one", "alpha-v1", "0644", "")?,
        f.file("usr/share/demo/two", "beta-v1", "0644", "")?,
    );
    f.package("demo/packed", "1.0.0-0", v1_body)?;
    let m1 = work.join("mirror-1");
    f.sign_release(&m1, 1, fresh, &anchor, &key)?;

    let cache = work.join("cache");
    let sync_from = |mirror: &Path| {
        mirror_release::sync_index(
            &cache,
            &anchor,
            Url::from_directory_path(mirror.join("metadata"))
                .unwrap()
                .as_str(),
            Url::from_directory_path(mirror.join("targets"))
                .unwrap()
                .as_str(),
            "canopa",
            &f.trust,
        )
    };
    sync_from(&m1)?;
    create_image(
        &f.root,
        &cache,
        "canopa",
        &f.trust,
        "x86_64",
        BTreeMap::new(),
    )?;
    let install = plan(
        &f.root,
        Request::Install {
            packages: vec!["demo/packed".into()],
        },
    )?;
    assert_eq!(fetch_plan(&f.root, &install)?, 2);

    // Both small payloads live intact inside cache/packs/*.cpsp, not as loose blobs.
    assert!(!cache.join("blobs").join(digest(b"alpha-v1")).exists());
    assert!(!cache.join("blobs").join(digest(b"beta-v1")).exists());
    let packs_v1: Vec<_> = fs::read_dir(cache.join("packs"))?
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().ends_with(".cpsp"))
        .map(|e| e.path())
        .collect();
    assert_eq!(packs_v1.len(), 1);

    // Apply stages directly from the cached pack, even with the mirror offline.
    let offline = work.join("mirror-1-offline");
    fs::rename(&m1, &offline)?;
    apply(&f.root, &install)?;
    assert_eq!(
        fs::read_to_string(f.root.join("usr/share/demo/one"))?,
        "alpha-v1"
    );
    assert_eq!(
        fs::read_to_string(f.root.join("usr/share/demo/two"))?,
        "beta-v1"
    );
    assert!(verify(&f.root)?.iter().all(|finding| !finding.is_error));

    // Corrupting the cached pack file is detected and repaired on re-fetch.
    fs::rename(&offline, &m1)?;
    let mut bad = fs::read(&packs_v1[0])?;
    let mid = bad.len() / 2;
    bad[mid] ^= 0xff;
    fs::write(&packs_v1[0], &bad)?;
    fs::write(f.root.join("usr/share/demo/one"), "damaged")?;
    let repair = plan(&f.root, Request::Repair { packages: vec![] })?;
    assert_eq!(fetch_plan(&f.root, &repair)?, 1);
    apply(&f.root, &repair)?;
    assert_eq!(
        fs::read_to_string(f.root.join("usr/share/demo/one"))?,
        "alpha-v1"
    );

    // Upgrade to v2 and verify pruning reclaims the unreferenced v1 pack.
    let v2_body = format!(
        "{}{}",
        f.file("usr/share/demo/one", "alpha-v2", "0644", "")?,
        f.file("usr/share/demo/two", "beta-v2", "0644", "")?,
    );
    f.package("demo/packed", "2.0.0-0", v2_body)?;
    withdraw_package(&f.repo, &f.private, "cps://canopa/demo/packed@1.0.0-0")?;
    let m2 = work.join("mirror-2");
    f.sign_release(&m2, 2, fresh, &anchor, &key)?;
    sync_from(&m2)?;
    let upgrade = plan(&f.root, Request::Update)?;
    assert_eq!(fetch_plan(&f.root, &upgrade)?, 2);
    apply(&f.root, &upgrade)?;
    assert_eq!(
        fs::read_to_string(f.root.join("usr/share/demo/one"))?,
        "alpha-v2"
    );

    let report = mirror_release::prune_payloads(
        &cache,
        "canopa",
        &f.trust,
        mirror_release::CacheRetention {
            catalogs: &[],
            images: std::slice::from_ref(&f.root),
            plans: &[],
        },
        true,
    )?;
    assert_eq!(report.packs.len(), 1);
    assert!(!packs_v1[0].exists());
    assert!(verify(&f.root)?.iter().all(|finding| !finding.is_error));

    // `cps repo verify` accepts a synced pack-backed cache, while `export` refuses `.tuf` caches.
    let check = mirror_release::verify_objects(&cache, "canopa", &f.trust, None)?;
    assert!(check.objects >= 2);
    let err =
        mirror_release::export(&cache, "canopa", &f.trust, &work.join("bad-export")).unwrap_err();
    assert!(format!("{err:#}").contains("TUF mirror cache"));

    // Corrupting packs/index must NOT cause prune-cache to delete the live v2 pack;
    // instead prune self-heals the index and preserves live payloads.
    let packs_v2: Vec<_> = fs::read_dir(cache.join("packs"))?
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().ends_with(".cpsp"))
        .map(|e| e.path())
        .collect();
    assert_eq!(packs_v2.len(), 1);
    fs::write(cache.join("packs/index"), b"damaged-index-bytes")?;
    let report = mirror_release::prune_payloads(
        &cache,
        "canopa",
        &f.trust,
        mirror_release::CacheRetention {
            catalogs: &[],
            images: std::slice::from_ref(&f.root),
            plans: &[],
        },
        true,
    )?;
    assert!(report.is_empty());
    assert!(packs_v2[0].exists());

    // Killed-fetch recovery: removing packs/index while leaving the intact .cpsp
    // file on disk lets offline repair reuse it without contacting the mirror.
    fs::remove_file(cache.join("packs/index"))?;
    let m2_offline = work.join("mirror-2-offline");
    fs::rename(&m2, &m2_offline)?;
    fs::write(f.root.join("usr/share/demo/one"), "damaged-v2")?;
    let repair_v2 = plan(&f.root, Request::Repair { packages: vec![] })?;
    assert_eq!(fetch_plan(&f.root, &repair_v2)?, 1);
    apply(&f.root, &repair_v2)?;
    assert_eq!(
        fs::read_to_string(f.root.join("usr/share/demo/one"))?,
        "alpha-v2"
    );
    fs::rename(&m2_offline, &m2)?;

    // Truncated live pack: even when a loose copy keeps the blob live, pruning
    // removes both the truncated pack file and its stale index record.
    fs::write(cache.join("blobs").join(digest(b"alpha-v2")), b"alpha-v2")?;
    fs::write(cache.join("blobs").join(digest(b"beta-v2")), b"beta-v2")?;
    fs::write(&packs_v2[0], b"truncated")?;
    let report = mirror_release::prune_payloads(
        &cache,
        "canopa",
        &f.trust,
        mirror_release::CacheRetention {
            catalogs: &[],
            images: std::slice::from_ref(&f.root),
            plans: &[],
        },
        true,
    )?;
    assert_eq!(report.packs.len(), 1);
    assert!(!packs_v2[0].exists());
    let scanned = crate::repo::release::pack_cache::scan_cached_packs(&cache)?;
    assert!(scanned.index.packs.is_empty());
    Ok(())
}

#[test]
fn packed_payload_prune_keeps_partly_live_pack() -> Result<()> {
    let f = Fixture::new()?;
    let work = f.dir.path();
    let anchor = work.join("root.json");
    let key = work.join("tuf.der");
    sign_root(&anchor, &key, None)?;
    let fresh = Timestamp::now().checked_add(jiff::Span::new().hours(24))?;

    // v1 has shared-blob + old-only-blob in one pack.
    f.package(
        "demo/partly",
        "1.0.0-0",
        format!(
            "{}{}",
            f.file("usr/share/partly/shared", "shared-bytes", "0644", "")?,
            f.file("usr/share/partly/old", "old-only-bytes", "0644", "")?,
        ),
    )?;
    let m1 = work.join("m1");
    f.sign_release(&m1, 1, fresh, &anchor, &key)?;
    let cache = work.join("cache");
    let sync_from = |mirror: &Path| {
        mirror_release::sync_index(
            &cache,
            &anchor,
            Url::from_directory_path(mirror.join("metadata"))
                .unwrap()
                .as_str(),
            Url::from_directory_path(mirror.join("targets"))
                .unwrap()
                .as_str(),
            "canopa",
            &f.trust,
        )
    };
    sync_from(&m1)?;
    create_image(
        &f.root,
        &cache,
        "canopa",
        &f.trust,
        "x86_64",
        BTreeMap::new(),
    )?;
    let install = plan(
        &f.root,
        Request::Install {
            packages: vec!["demo/partly".into()],
        },
    )?;
    assert_eq!(fetch_plan(&f.root, &install)?, 2);
    apply(&f.root, &install)?;

    // v2 keeps shared-blob (single file -> standalone) and withdraws v1.
    // v1's pack still provides shared-blob, so prune must retain the partly-live pack.
    f.package(
        "demo/partly",
        "2.0.0-0",
        f.file("usr/share/partly/shared", "shared-bytes", "0644", "")?,
    )?;
    withdraw_package(&f.repo, &f.private, "cps://canopa/demo/partly@1.0.0-0")?;
    let m2 = work.join("m2");
    f.sign_release(&m2, 2, fresh, &anchor, &key)?;
    sync_from(&m2)?;
    let upgrade = plan(&f.root, Request::Update)?;
    assert_eq!(fetch_plan(&f.root, &upgrade)?, 0);
    apply(&f.root, &upgrade)?;

    let report = mirror_release::prune_payloads(
        &cache,
        "canopa",
        &f.trust,
        mirror_release::CacheRetention {
            catalogs: &[],
            images: std::slice::from_ref(&f.root),
            plans: &[],
        },
        true,
    )?;
    assert!(report.is_empty());
    let packs_left: Vec<_> = fs::read_dir(cache.join("packs"))?
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().ends_with(".cpsp"))
        .collect();
    assert_eq!(packs_left.len(), 1);
    Ok(())
}
