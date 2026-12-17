//! Withdrawals and obsoletions, and what caches and pruning keep
//! after them.

use super::*;

#[test]
fn release_batch_checks_its_base_and_keeps_withdrawals_atomic() -> Result<()> {
    let f = Fixture::new()?;
    f.package("test/one", "1.0.0-0", String::new())?;
    f.package("test/two", "1.0.0-0", String::new())?;
    let pointer = f.repo.join("current");
    let base = fs::read_to_string(&pointer)?;
    let release = f.dir.path().join("release.kdl");
    let write = |second: &str| {
        fs::write(
            &release,
            format!(
                "schema-version 1 kind=\"publish-release\"\nrelease \"canopa\" base-sha256={:?} {{\n    withdraw \"cps://canopa/test/one@1.0.0-0\"\n    withdraw {second:?}\n}}\n",
                base.trim(),
            ),
        )
    };
    write("cps://canopa/test/missing@1.0.0-0")?;
    let error = publish_release(&f.repo, &f.private, &release).unwrap_err();
    assert!(error.to_string().contains("no published package"));
    assert_eq!(fs::read_to_string(&pointer)?, base);
    assert!(list_withdrawals(&f.repo, "canopa", &f.trust)?.is_empty());

    write("cps://canopa/test/one@1.0.0-0")?;
    let error = publish_release(&f.repo, &f.private, &release).unwrap_err();
    assert!(format!("{error:#}").contains("duplicate release action"));

    write("cps://canopa/test/two@1.0.0-0")?;
    let publish = |mode| {
        crate::repo::publish_release(crate::repo::PublishRequest {
            repo: &f.repo,
            keys: &f.private,
            input: crate::repo::ReleaseInput {
                document: &release,
                source_cache: None,
                mode,
            },
        })
    };
    let prepared = publish(crate::ReleaseMode::Prepare)?;
    assert_eq!(fs::read_to_string(&pointer)?, base);
    let key = read_trust_root(&f.trust)?;
    assert!(
        snapshot(&f.repo, "canopa", &key, Some(&prepared))?
            .packages
            .is_empty()
    );
    let wrong = "0".repeat(64);
    assert!(publish(crate::ReleaseMode::RequireCandidate(&wrong)).is_err());
    assert_eq!(fs::read_to_string(&pointer)?, base);
    let committed = publish(crate::ReleaseMode::RequireCandidate(&prepared))?;
    assert_eq!(committed, prepared);
    assert_eq!(fs::read_to_string(&pointer)?.trim(), committed);
    assert_eq!(list_withdrawals(&f.repo, "canopa", &f.trust)?.len(), 2);
    assert!(snapshot(&f.repo, "canopa", &key, None)?.packages.is_empty());
    assert_eq!(
        snapshot(&f.repo, "canopa", &key, Some(base.trim()))?
            .packages
            .len(),
        2
    );

    let error = publish_release(&f.repo, &f.private, &release).unwrap_err();
    assert!(error.to_string().contains("release base is stale"));
    assert_eq!(fs::read_to_string(&pointer)?.trim(), committed);
    Ok(())
}

#[test]
fn standalone_and_companion_publishers_keep_withdrawals_after_cache_replacement() -> Result<()> {
    let f = Fixture::new()?;
    let seed = Fixture::new()?;
    for name in [
        "library/runtime",
        "test/retired",
        "test/successor",
        "test/fork-one",
        "test/fork-two",
    ] {
        seed.package_as("seed", name, "1.0.0-0", String::new())?;
    }
    f.package(
        "desktop/base",
        "1.0.0-0",
        f.file(COMPOSITOR, "base", "0755", "")? + "    require \"library/runtime\"\n",
    )?;
    let retire = |name| {
        withdraw_package(
            &seed.repo,
            &seed.private,
            &format!("cps://seed/test/{name}@1.0.0-0"),
        )
    };
    let primary_pointer = f.repo.join("current");
    let seed_pointer = seed.repo.join("current");
    let publish_profile = || -> Result<()> {
        let pin = fs::read_to_string(&seed_pointer)?;
        fs::write(
            f.repo.join("publish-policy.kdl"),
            format!(
                r#"schema-version 1 kind="publish-policy"
publisher "canopa" {{
    builder-key "unused.der"
    profile "desktop" architecture="x86_64" {{
        package "desktop/base"
        publisher "seed" catalog-sha256={:?} {{
            repository {:?}
            trust-root {:?}
        }}
    }}
}}
"#,
                pin.trim(),
                seed.repo,
                seed.trust,
            ),
        )?;
        let release = f.dir.path().join("refresh.kdl");
        let base = fs::read_to_string(&primary_pointer)?;
        fs::write(
            &release,
            format!(
                "schema-version 1 kind=\"publish-release\"\nrelease \"canopa\" base-sha256={:?} refresh-profiles=#true\n",
                base.trim(),
            ),
        )?;
        publish_release(&f.repo, &f.private, &release)?;
        Ok(())
    };
    publish_profile()?;
    let primary_branch = fs::read_to_string(&primary_pointer)?;
    let seed_branch = fs::read_to_string(&seed_pointer)?;
    retire("retired")?;
    let applied_seed = fs::read_to_string(&seed_pointer)?;
    publish_profile()?;
    let config = f.dir.path().join("image.kdl");
    fs::write(
        &config,
        format!(
            r#"schema-version 1 kind="image-config"
architecture "x86_64"
release-profile "desktop"
publisher "canopa" {{ repository {:?}; trust-root {:?}; }}
publisher "seed" {{ repository {:?}; trust-root {:?}; }}
"#,
            f.repo, f.trust, seed.repo, seed.trust,
        ),
    )?;
    let plain = f.dir.path().join("plain");
    create_image(
        &plain,
        &seed.repo,
        "seed",
        &seed.trust,
        "x86_64",
        BTreeMap::new(),
    )?;
    apply(
        &plain,
        &plan(
            &plain,
            Request::Install {
                packages: vec!["library/runtime".into()],
            },
        )?,
    )?;
    create_configured_image(&f.root, &config)?;
    let install = plan(&f.root, Request::InstallProfile)?;
    interrupt_apply_at(
        &f.root,
        &f.dir.path().join("pending.json"),
        &install,
        COMPOSITOR,
    )?;
    for repo in [&f.repo, &seed.repo] {
        fs::rename(repo, repo.with_extension("offline"))?;
    }
    let replacements = [
        ("canopa".to_owned(), f.repo.with_extension("offline")),
        ("seed".to_owned(), seed.repo.with_extension("offline")),
    ];
    let error = crate::set_publisher_repositories(&f.root, &replacements).unwrap_err();
    assert!(error.to_string().contains("incomplete transaction"));
    apply(&f.root, &install)?;
    let error = plan(
        &f.root,
        Request::ChangeFacet {
            facets: BTreeMap::from([("doc.man".into(), Some(false))]),
            with_dependencies: false,
        },
    )
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("the signed release profile fixes this image's image-wide facets")
    );
    assert!(verify(&f.root)?.iter().all(|finding| !finding.is_error));
    {
        let cached = seed.repo.with_extension("offline");
        let previous = crate::repo::catalog_bytes(&cached, seed_branch.trim())?;
        let applied = crate::repo::catalog_bytes(&cached, applied_seed.trim())?;
        let sequence = crate::repo::read_catalog(
            &cached,
            seed_branch.trim(),
            "seed",
            &read_trust_root(&seed.trust)?,
        )?
        .sequence();
        let db = rusqlite::Connection::open(f.root.join("usr/lib/sysimage/cps/state.sqlite"))?;
        let settings: String =
            db.query_row("SELECT data FROM image WHERE id=1", [], |row| row.get(0))?;
        db.execute(
            "UPDATE image SET data=json_set(data, '$.catalog_checkpoints.seed.catalog', ?1,
             '$.catalog_checkpoints.seed.sequence', ?2) WHERE id=1",
            (seed_branch.trim(), i64::try_from(sequence)?),
        )?;
        db.execute(
            "UPDATE catalog_archives SET catalog=?1 WHERE publisher='seed'",
            [previous],
        )?;
        let error = verify(&f.root).unwrap_err();
        assert!(
            format!("{error:#}")
                .contains("archived catalog for seed differs from the signed profile pin")
        );
        db.execute("UPDATE image SET data=?1 WHERE id=1", [settings])?;
        db.execute(
            "UPDATE catalog_archives SET catalog=?1 WHERE publisher='seed'",
            [applied],
        )?;
    }
    for repo in [&f.repo, &seed.repo] {
        fs::rename(repo.with_extension("offline"), repo)?;
    }

    retire("successor")?;
    publish_profile()?;
    let good_primary = fs::read_to_string(&primary_pointer)?;
    let good_seed = fs::read_to_string(&seed_pointer)?;
    let good_plan = plan(&f.root, Request::Update)?;
    let plain_plan = plan(&plain, Request::Update)?;

    fs::write(&seed_pointer, seed_branch)?;
    fs::write(&primary_pointer, primary_branch)?;
    retire("fork-one")?;
    publish_profile()?;
    retire("fork-two")?;
    publish_profile()?;
    fs::remove_file(seed.repo.join("catalogs").join(applied_seed.trim()))?;
    let reason = "release drops or changes the withdrawal for cps://seed/test/retired";
    for image in [&f.root, &plain] {
        let error = plan(image, Request::Update).unwrap_err();
        assert!(format!("{error:#}").contains(reason), "{error:#}");
        let error = list_packages(image, Scope::Available).unwrap_err();
        assert!(format!("{error:#}").contains(reason), "{error:#}");
        let error = package_manifest(image, "cps://seed/library/runtime", true).unwrap_err();
        assert!(format!("{error:#}").contains(reason), "{error:#}");
    }
    let mut fork = good_plan.clone();
    for (publisher, pointer) in [("canopa", &primary_pointer), ("seed", &seed_pointer)] {
        fork.catalogs
            .insert(publisher.into(), fs::read_to_string(pointer)?.trim().into());
    }
    let error = apply(&f.root, &fork).unwrap_err();
    assert!(format!("{error:#}").contains(reason), "{error:#}");
    let extras = Fixture::new()?;
    extras.package_as("extras", "apps/extra", "1.0.0-0", String::new())?;
    crate::add_publisher(&f.root, "extras", &extras.repo, &extras.trust)?;
    check_guarded_sync(&f, &seed, &plain, [&good_primary, &good_seed], reason)?;

    for (source, (_, replacement)) in [&f.repo, &seed.repo].into_iter().zip(&replacements) {
        fs::rename(source, replacement)?;
    }
    let settings = || crate::image::Image::open_query(&f.root)?.settings();
    let before = settings()?;
    let error = crate::set_publisher_repositories(&f.root, &replacements).unwrap_err();
    assert!(format!("{error:#}").contains(reason), "{error:#}");
    assert_eq!(settings()?, before);
    assert_eq!(crate::list_publishers(&f.root)?[0].repository, f.repo);
    assert_eq!(crate::list_publishers(&f.root)?[1].repository, seed.repo);
    let error = crate::set_publisher_repositories(&plain, &replacements[1..]).unwrap_err();
    assert!(format!("{error:#}").contains(reason), "{error:#}");
    assert_eq!(crate::list_publishers(&plain)?[0].repository, seed.repo);

    fs::write(replacements[0].1.join("current"), good_primary)?;
    fs::write(replacements[1].1.join("current"), good_seed)?;
    crate::set_publisher_repositories(&f.root, &replacements)?;
    let mut expected = before;
    expected.publisher_generation += 1;
    assert_eq!(settings()?, expected);
    crate::set_publisher_repositories(&f.root, &replacements)?;
    assert_eq!(settings()?, expected);
    assert_eq!(
        crate::list_publishers(&f.root)?[0].repository,
        replacements[0].1
    );
    assert_eq!(
        crate::list_publishers(&f.root)?[1].repository,
        replacements[1].1
    );
    assert!(
        apply(&f.root, &good_plan)
            .unwrap_err()
            .to_string()
            .contains("publisher configuration changed")
    );
    apply(&f.root, &plan(&f.root, Request::Update)?)?;
    crate::set_publisher_repositories(&plain, &replacements[1..])?;
    assert!(
        apply(&plain, &plain_plan)
            .unwrap_err()
            .to_string()
            .contains("publisher configuration changed")
    );
    apply(&plain, &plan(&plain, Request::Update)?)?;
    Ok(())
}

fn check_guarded_sync(
    primary: &Fixture,
    seed: &Fixture,
    plain: &Path,
    good: [&str; 2],
    reason: &str,
) -> Result<()> {
    let work = primary.dir.path();
    let anchor = work.join("root.json");
    let tuf_key = work.join("tuf-key.der");
    sign_root(&anchor, &tuf_key, None)?;
    let fresh = Timestamp::now().checked_add(jiff::Span::new().hours(24))?;
    let primary_pointer = primary.repo.join("current");
    let seed_pointer = seed.repo.join("current");
    let primary_fork = fs::read_to_string(&primary_pointer)?;
    let seed_fork = fs::read_to_string(&seed_pointer)?;
    let endpoint = |mirror: &Path, role| Url::from_directory_path(mirror.join(role)).unwrap();
    let plain_cache = work.join("guarded-standalone");
    let sync_plain = |mirror: &Path| {
        mirror_release::sync_release(mirror_release::SyncRequest {
            repo: &plain_cache,
            trusted_root: &anchor,
            sources: mirror_release::MirrorSources::explicit(mirror_release::Mirror::new(
                endpoint(mirror, "metadata").as_str(),
                endpoint(mirror, "targets").as_str(),
            )?),
            publisher: "seed",
            trust_key: &seed.trust,
            index_only: true,
            target: mirror_release::SyncTarget::Current {
                image: Some(plain),
                required: &[],
            },
        })
    };
    let fork_mirror = work.join("fork-seed-mirror");
    seed.sign_publisher_release(&fork_mirror, 1, fresh, &anchor, &tuf_key, "seed")?;
    let error = sync_plain(&fork_mirror).unwrap_err();
    assert!(format!("{error:#}").contains(reason), "{error:#}");
    assert!(!plain_cache.join("current").exists());
    assert!(!plain_cache.join(".tuf/catalog").exists());

    let primary_cache = work.join("guarded-primary");
    let seed_cache = work.join("guarded-companion");
    let config = work.join("guarded-sync.kdl");
    let sync_profile = |primary_mirror: &Path, seed_mirror: &Path| -> Result<String> {
        let mut document =
            "schema-version 1 kind=\"image-config\"\narchitecture \"x86_64\"\nrelease-profile \"desktop\"\n".to_owned();
        for (name, repo, key, mirror) in [
            ("canopa", &primary_cache, &primary.trust, primary_mirror),
            ("seed", &seed_cache, &seed.trust, seed_mirror),
        ] {
            document.push_str(&format!(
                "publisher {name:?} {{ repository {repo:?}; trust-root {key:?}; }}\n"
            ));
            document.push_str(&format!(
                "mirror {name:?} root={anchor:?} metadata={:?} targets={:?}\n",
                endpoint(mirror, "metadata").as_str(),
                endpoint(mirror, "targets").as_str()
            ));
        }
        fs::write(&config, document)?;
        mirror_release::sync_profile_for_image(&config, true, &primary.root)
    };
    let fork_primary_mirror = work.join("fork-primary-mirror");
    primary.sign_release(&fork_primary_mirror, 1, fresh, &anchor, &tuf_key)?;
    // The companion's current catalog preserves the applied withdrawal. The
    // higher-sequence fork pinned by the primary is still retained and invalid.
    withdraw_package(&seed.repo, &seed.private, "cps://seed/test/retired@1.0.0-0")?;
    let export = work.join("seed-with-fork");
    mirror_release::export_with_retained(
        &seed.repo,
        "seed",
        &seed.trust,
        &export,
        &[seed_fork.trim().to_owned()],
    )?;
    let retained_fork = work.join("retained-fork-mirror");
    sign_export(&export, &retained_fork, 1, fresh, &anchor, &tuf_key)?;
    let error = sync_profile(&fork_primary_mirror, &retained_fork).unwrap_err();
    assert!(format!("{error:#}").contains(reason), "{error:#}");
    for repo in [&primary_cache, &seed_cache] {
        assert!(!repo.join("current").exists());
        assert!(!repo.join(".tuf/catalog").exists());
    }

    fs::write(&primary_pointer, good[0])?;
    fs::write(&seed_pointer, good[1])?;
    let good_primary = work.join("good-primary-mirror");
    let good_seed = work.join("good-seed-mirror");
    primary.sign_release(&good_primary, 2, fresh, &anchor, &tuf_key)?;
    seed.sign_publisher_release(&good_seed, 2, fresh, &anchor, &tuf_key, "seed")?;
    assert_eq!(sync_plain(&good_seed)?, good[1].trim());
    assert_eq!(sync_profile(&good_primary, &good_seed)?, good[0].trim());
    assert_eq!(fs::read_to_string(primary_cache.join("current"))?, good[0]);
    assert_eq!(fs::read_to_string(seed_cache.join("current"))?, good[1]);
    fs::write(primary_pointer, primary_fork)?;
    fs::write(seed_pointer, seed_fork)?;
    Ok(())
}

#[test]
fn tuf_obsoletion_removes_only_when_dependencies_allow_and_preserves_history() -> Result<()> {
    use crate::query::{Scope, list_packages, package_manifest};

    const NAME: &str = "library/legacy";
    const OLD: &str = "cps://canopa/library/legacy@1.0.0-0";
    const CUTOFF: &str = "cps://canopa/library/legacy@2.0.0-0";
    let f = Fixture::new()?;
    let extras = Fixture::new()?;
    let work = f.dir.path();
    let cache = work.join("cache");
    let anchor = work.join("root.json");
    let tuf_key = work.join("tuf-key.der");
    sign_root(&anchor, &tuf_key, None)?;
    let fresh = Timestamp::now().checked_add(jiff::Span::new().hours(24))?;
    let sync = |version| {
        let mirror = work.join(format!("mirror-{version}"));
        f.sign_release(&mirror, version, fresh, &anchor, &tuf_key)?;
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
    let create = |root: &Path| -> Result<()> {
        create_image(root, &cache, "canopa", &f.trust, "x86_64", BTreeMap::new())?;
        crate::add_publisher(root, "extras", &extras.repo, &extras.trust)
    };
    let install = |root: &Path, package: &str| {
        plan(
            root,
            Request::Install {
                packages: vec![package.to_owned()],
            },
        )
    };
    let config = f.file(CONFIG, "vendor", "0644", "preserve=#true")?;
    f.package(
        NAME,
        "1.0.0-0",
        f.file(LIBRARY, "legacy", "0644", "")? + &config,
    )?;
    f.package(
        "desktop/compositor",
        "1.0.0-0",
        f.file(COMPOSITOR, "original", "0755", "")? + &dependency("require", NAME, "1.0.0-0"),
    )?;
    extras.package_as("extras", NAME, "9.0.0-0", String::new())?;
    let base = sync(1)?;
    create(&f.root)?;
    apply(&f.root, &install(&f.root, "desktop/compositor")?)?;
    fs::write(f.root.join(CONFIG), "local settings")?;
    let historical = work.join("historical");
    create(&historical)?;
    let saved = install(&historical, OLD)?;
    let skipped = work.join("skipped");
    create(&skipped)?;
    apply(&skipped, &install(&skipped, OLD)?)?;

    let release = work.join("retire.kdl");
    let retire = |id: &str| {
        fs::write(
            &release,
            format!(
                "schema-version 1 kind=\"publish-release\"\nrelease \"canopa\" base-sha256={base:?} {{\n    obsolete {id:?}\n}}\n"
            ),
        )?;
        publish_release(&f.repo, &f.private, &release)
    };
    assert!(
        retire(OLD)
            .unwrap_err()
            .to_string()
            .contains("must be newer")
    );
    let retired = retire(CUTOFF)?;
    assert_eq!(sync(2)?, retired);
    assert_eq!(list_obsoletions(&cache, "canopa", &f.trust)?, [CUTOFF]);
    assert!(list_withdrawals(&cache, "canopa", &f.trust)?.contains_key(OLD));
    let error = plan(&f.root, Request::Update).unwrap_err();
    assert!(format!("{error:#}").contains(NAME));
    assert_eq!(fs::read_to_string(f.root.join(LIBRARY))?, "legacy");
    assert_eq!(fs::read_to_string(f.root.join(COMPOSITOR))?, "original");

    let fresh_root = work.join("fresh");
    create(&fresh_root)?;
    let error = install(&fresh_root, NAME).unwrap_err();
    assert!(error.to_string().contains("is obsolete through 2.0.0-0"));
    assert!(
        install(&fresh_root, OLD)
            .unwrap_err()
            .to_string()
            .contains("is obsolete")
    );
    assert!(
        package_manifest(&fresh_root, NAME, true)
            .unwrap_err()
            .to_string()
            .contains("is obsolete")
    );
    assert!(
        list_packages(&fresh_root, Scope::Available)?
            .iter()
            .all(|row| row.name != NAME)
    );
    let qualified = "cps://extras/library/legacy@9.0.0-0";
    apply(&fresh_root, &install(&fresh_root, qualified)?)?;
    apply(&fresh_root, &plan(&fresh_root, Request::Update)?)?;
    assert!(
        list_packages(&fresh_root, Scope::Installed)?
            .iter()
            .any(|row| row.id == qualified)
    );

    f.package(
        "desktop/compositor",
        "2.0.0-0",
        f.file(COMPOSITOR, "current", "0755", "")?,
    )?;
    sync(3)?;
    let update = plan(&f.root, Request::Update)?;
    assert!(
        update
            .summary()
            .contains("Remove cps://canopa/library/legacy")
    );
    apply(&f.root, &update)?;
    assert!(!f.root.join(LIBRARY).exists());
    assert_eq!(fs::read_to_string(f.root.join(CONFIG))?, "local settings");
    assert_eq!(fs::read_to_string(f.root.join(COMPOSITOR))?, "current");
    assert!(verify(&f.root)?.iter().all(|finding| !finding.is_error));

    apply(&historical, &saved)?;
    assert_eq!(fs::read_to_string(historical.join(LIBRARY))?, "legacy");
    apply(&historical, &plan(&historical, Request::Update)?)?;
    assert!(list_packages(&historical, Scope::Installed)?.is_empty());
    assert!(!historical.join(LIBRARY).exists());
    assert!(
        f.package(NAME, "2.0.0-0", String::new())
            .unwrap_err()
            .to_string()
            .contains("obsolete")
    );
    f.package(NAME, "3.0.0-0", f.file(LIBRARY, "revived", "0644", "")?)?;
    sync(4)?;
    apply(&skipped, &plan(&skipped, Request::Update)?)?;
    assert_eq!(fs::read_to_string(skipped.join(LIBRARY))?, "revived");
    assert_eq!(list_obsoletions(&cache, "canopa", &f.trust)?, [CUTOFF]);
    Ok(())
}

#[test]
fn tuf_withdrawal_keeps_cached_recovery_and_rejects_resurrection() -> Result<()> {
    use crate::query::{Scope, list_packages, package_manifest};

    let f = Fixture::new()?;
    let work = f.dir.path();
    let anchor = work.join("root.json");
    let tuf_key = work.join("tuf-key.der");
    sign_root(&anchor, &tuf_key, None)?;
    let fresh = Timestamp::now().checked_add(jiff::Span::new().hours(24))?;
    let cache = work.join("cache");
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
    let create = |root: &Path, cache: &Path| {
        create_image(root, cache, "canopa", &f.trust, "x86_64", BTreeMap::new())
    };
    let install = |root: &Path, package: &str| {
        plan(
            root,
            Request::Install {
                packages: vec![package.to_owned()],
            },
        )
    };
    f.package(
        "desktop/compositor",
        "1.0.0-0",
        f.file(COMPOSITOR, "previous", "0755", "")?,
    )?;
    let previous = fs::read_to_string(f.repo.join("current"))?;
    f.package(
        "desktop/compositor",
        "2.0.0-0",
        f.file(COMPOSITOR, "withdrawn", "0755", "")?,
    )?;
    let (id, envelope) = attach_evidence(&f, previous.trim(), &Fixture::new()?)?;
    let original = work.join("original");
    let resurrected = work.join("resurrected");
    f.sign_release(&original, 1, fresh, &anchor, &tuf_key)?;
    f.sign_release(&resurrected, 3, fresh, &anchor, &tuf_key)?;
    let original_hash = refresh(&cache, &original)?;
    let key = read_trust_root(&f.trust)?;
    let published = snapshot(&cache, "canopa", &key, Some(&original_hash))?;
    let retired = published
        .packages
        .iter()
        .find(|pkg| pkg.manifest.id() == id)
        .unwrap();
    create(&f.root, &cache)?;
    let saved = install(&f.root, &id)?;

    for invalid in [
        "desktop/compositor@2.0.0-0",
        "cps://extras/desktop/compositor@2.0.0-0",
        "cps://canopa/desktop/compositor@3.0.0-0",
    ] {
        assert!(withdraw_package(&f.repo, &f.private, invalid).is_err());
    }
    assert!(withdraw_package(&f.repo, &Fixture::new()?.private, &id).is_err());
    assert!(withdraw_package(&cache, &f.private, &id).is_err());
    assert_eq!(
        fs::read_to_string(f.repo.join("current"))?.trim(),
        original_hash
    );

    withdraw_package(&f.repo, &f.private, &id)?;
    let withdrawn_pointer = fs::read_to_string(f.repo.join("current"))?;
    withdraw_package(&f.repo, &f.private, &id)?;
    let error = publish(&f.repo, &f.proto, &f.recipe, &f.private).unwrap_err();
    assert!(error.to_string().contains("was withdrawn"));
    assert_eq!(
        fs::read_to_string(f.repo.join("current"))?,
        withdrawn_pointer
    );
    assert_eq!(
        read_attestation(&f.repo, "canopa", &f.trust, &id)?,
        envelope
    );

    let withdrawn = work.join("withdrawn");
    f.sign_release(&withdrawn, 2, fresh, &anchor, &tuf_key)?;
    let withdrawn_hash = refresh(&cache, &withdrawn)?;
    assert_eq!(withdrawn_hash, withdrawn_pointer.trim());
    assert_eq!(refresh(&cache, &withdrawn)?, withdrawn_hash);
    assert_eq!(
        list_withdrawals(&cache, "canopa", &f.trust)?,
        BTreeMap::from([(id.clone(), retired.sha256.clone())])
    );
    assert_eq!(read_attestation(&cache, "canopa", &f.trust, &id)?, envelope);

    let new_cache = work.join("new-cache");
    assert_eq!(refresh(&new_cache, &withdrawn)?, withdrawn_hash);
    assert!(!new_cache.join("manifests").join(&retired.sha256).exists());
    assert!(!new_cache.join("blobs").join(digest(b"withdrawn")).exists());
    assert!(
        !new_cache
            .join("attestations")
            .join(digest(&envelope))
            .exists()
    );
    let new_root = work.join("new-root");
    create(&new_root, &new_cache)?;
    assert_eq!(
        list_packages(&new_root, Scope::Available)?[0].id,
        "cps://canopa/desktop/compositor@1.0.0-0"
    );
    assert!(package_manifest(&new_root, &id, true).is_err());
    let error = install(&new_root, &id).unwrap_err();
    assert!(error.to_string().contains("was withdrawn"));
    apply(&new_root, &install(&new_root, "desktop/compositor")?)?;
    assert_eq!(fs::read_to_string(new_root.join(COMPOSITOR))?, "previous");

    apply(&f.root, &saved)?;
    let error = install(&f.root, "desktop/compositor@2.0.0-0").unwrap_err();
    assert!(error.to_string().contains("was withdrawn"));
    apply(&f.root, &plan(&f.root, Request::Update)?)?;
    assert_eq!(fs::read_to_string(f.root.join(COMPOSITOR))?, "withdrawn");
    fs::write(f.root.join(COMPOSITOR), "damaged")?;
    let repair = plan(&f.root, Request::Repair { packages: vec![] })?;
    apply(&f.root, &repair)?;
    assert_eq!(fs::read_to_string(f.root.join(COMPOSITOR))?, "withdrawn");

    let error = refresh(&cache, &resurrected).unwrap_err();
    assert!(error.to_string().contains("catalog rollback or fork"));
    assert_eq!(
        fs::read_to_string(cache.join("current"))?.trim(),
        withdrawn_hash
    );

    f.package(
        "desktop/compositor",
        "3.0.0-0",
        f.file(COMPOSITOR, "replacement", "0755", "")?,
    )?;
    let replacement = work.join("replacement");
    f.sign_release(&replacement, 4, fresh, &anchor, &tuf_key)?;
    refresh(&cache, &replacement)?;
    apply(&f.root, &plan(&f.root, Request::Update)?)?;
    assert_eq!(fs::read_to_string(f.root.join(COMPOSITOR))?, "replacement");
    assert!(verify(&f.root)?.iter().all(|finding| !finding.is_error));
    Ok(())
}

#[test]
fn withdrawal_pruning_keeps_pins_installed_packages_and_identities() -> Result<()> {
    let f = Fixture::new()?;
    f.package(
        "apps/tool",
        "1.0.0-0",
        f.file(COMPOSITOR, "one", "0755", "")?,
    )?;
    f.package(
        "apps/tool",
        "2.0.0-0",
        f.file(COMPOSITOR, "two", "0755", "")?,
    )?;
    f.package("apps/other", "1.0.0-0", String::new())?;
    f.create()?;
    let install = plan(
        &f.root,
        Request::Install {
            packages: vec!["apps/tool@1.0.0-0".into()],
        },
    )?;
    apply(&f.root, &install)?;
    let installed = fs::read_to_string(f.repo.join("current"))?
        .trim()
        .to_owned();
    withdraw_package(&f.repo, &f.private, "cps://canopa/apps/tool@1.0.0-0")?;
    withdraw_package(&f.repo, &f.private, "cps://canopa/apps/other@1.0.0-0")?;
    let withdrawn = fs::read_to_string(f.repo.join("current"))?
        .trim()
        .to_owned();
    assert_eq!(list_withdrawals(&f.repo, "canopa", &f.trust)?.len(), 2);
    let key = read_trust_root(&f.trust)?;
    let sequence = crate::repo::read_catalog(&f.repo, &withdrawn, "canopa", &key)?.sequence();

    let error =
        crate::prune_withdrawals(&f.repo, "canopa", &f.private, &installed, sequence).unwrap_err();
    assert!(format!("{error:#}").contains("pruning base is stale"));
    let error = crate::prune_withdrawals(&f.repo, "canopa", &f.private, &withdrawn, sequence + 1)
        .unwrap_err();
    assert!(format!("{error:#}").contains("beyond the current catalog sequence"));
    // The first withdrawal happened at sequence - 1; prune only that one.
    let (pruned, count) =
        crate::prune_withdrawals(&f.repo, "canopa", &f.private, &withdrawn, sequence - 1)?;
    assert_eq!(count, 1);
    assert_eq!(
        list_withdrawals(&f.repo, "canopa", &f.trust)?
            .into_keys()
            .collect::<Vec<_>>(),
        ["cps://canopa/apps/other@1.0.0-0"]
    );
    let error =
        crate::prune_withdrawals(&f.repo, "canopa", &f.private, &pruned, sequence - 2).unwrap_err();
    assert!(format!("{error:#}").contains("must not move back"));

    // Pruned identities stay reserved and stay admitted for installed images.
    let error = f
        .package(
            "apps/tool",
            "1.0.0-0",
            f.file(COMPOSITOR, "new", "0755", "")?,
        )
        .unwrap_err();
    assert!(format!("{error:#}").contains("was withdrawn and cannot be republished"));
    let previous = crate::repo::read_catalog(&f.repo, &installed, "canopa", &key)?;
    let next = crate::repo::read_catalog(&f.repo, &pruned, "canopa", &key)?;
    previous.check_successor(&next)?;
    let refresh = plan(
        &f.root,
        Request::Install {
            packages: vec!["apps/tool".into()],
        },
    )?;
    assert!(
        refresh.summary().contains("2.0.0-0"),
        "{}",
        refresh.summary()
    );
    let keep = plan(
        &f.root,
        Request::Install {
            packages: vec!["apps/tool@1.0.0-0".into()],
        },
    )
    .unwrap_err();
    assert!(format!("{keep:#}").contains("was withdrawn"), "{keep:#}");
    let mark = plan(
        &f.root,
        Request::Install {
            packages: vec!["apps/other".into()],
        },
    );
    assert!(mark.is_err());

    // A transaction on the pruned catalog keeps the pruned package installed
    // and the image still verifies its admission offline.
    f.package("apps/new", "1.0.0-0", String::new())?;
    let added = plan(
        &f.root,
        Request::Install {
            packages: vec!["apps/new".into()],
        },
    )?;
    apply(&f.root, &added)?;
    assert_eq!(fs::read_to_string(f.root.join(COMPOSITOR))?, "one");
    fs::rename(&f.repo, f.repo.with_extension("offline"))?;
    assert!(verify(&f.root)?.is_empty());
    fs::rename(f.repo.with_extension("offline"), &f.repo)?;

    // The pinned catalog of the original install still reads in full.
    let pinned = snapshot(&f.repo, "canopa", &key, Some(&installed))?;
    assert_eq!(pinned.packages.len(), 3);
    Ok(())
}

#[test]
fn gc_removes_retired_and_old_catalog_objects_while_preserving_kept() -> Result<()> {
    let f = Fixture::new()?;
    let keep_blob = crate::model::digest(b"keep-payload");
    let withdrawn_blob = crate::model::digest(b"withdrawn-payload");
    let retired_blob = crate::model::digest(b"retired-payload");
    f.package(
        "apps/keep",
        "1.0.0-0",
        f.file("usr/bin/keep", "keep-payload", "0755", "")?,
    )?;
    f.package(
        "apps/withdrawn",
        "1.0.0-0",
        f.file("usr/bin/withdrawn", "withdrawn-payload", "0755", "")?,
    )?;
    f.package(
        "apps/retired",
        "1.0.0-0",
        f.file("usr/bin/retired", "retired-payload", "0755", "")?,
    )?;
    let before_withdraw = fs::read_to_string(f.repo.join("current"))?
        .trim()
        .to_owned();

    withdraw_package(&f.repo, &f.private, "cps://canopa/apps/retired@1.0.0-0")?;
    let after_first_withdraw = fs::read_to_string(f.repo.join("current"))?
        .trim()
        .to_owned();
    let key = read_trust_root(&f.trust)?;
    let first_seq = crate::repo::read_catalog(&f.repo, &after_first_withdraw, "canopa", &key)?
        .sequence();

    withdraw_package(&f.repo, &f.private, "cps://canopa/apps/withdrawn@1.0.0-0")?;
    let after_second_withdraw = fs::read_to_string(f.repo.join("current"))?
        .trim()
        .to_owned();

    // Prune only the first withdrawal so `apps/retired` becomes a tombstone while
    // `apps/withdrawn` remains an unpruned withdrawal.
    let (_, pruned) = crate::prune_withdrawals(
        &f.repo,
        "canopa",
        &f.private,
        &after_second_withdraw,
        first_seq,
    )?;
    assert_eq!(pruned, 1);

    let blobs = f.repo.join("blobs");
    assert!(blobs.join(&keep_blob).is_file());
    assert!(blobs.join(&withdrawn_blob).is_file());
    assert!(blobs.join(&retired_blob).is_file());

    // Dry-run reports unreachable objects without deleting anything.
    let preview = mirror_release::gc_repository(&f.repo, "canopa", &f.trust, &[], true)?;
    assert!(preview.objects > 0);
    assert!(preview.removed_by_kind.contains_key("blobs"));
    assert!(preview.removed_by_kind.contains_key("manifests"));
    assert!(preview.removed_by_kind.contains_key("catalogs"));
    assert!(blobs.join(&retired_blob).is_file());

    // Keeping the pre-withdrawal catalog retains the retired package's objects.
    let kept = mirror_release::gc_repository(
        &f.repo,
        "canopa",
        &f.trust,
        std::slice::from_ref(&before_withdraw),
        false,
    )?;
    assert!(kept.objects > 0);
    assert!(blobs.join(&retired_blob).is_file());
    assert!(f.repo.join("catalogs").join(&before_withdraw).is_file());

    // Full GC without kept historical catalogs sweeps retired objects and old
    // catalogs while preserving active packages and unpruned withdrawals.
    let swept = mirror_release::gc_repository(&f.repo, "canopa", &f.trust, &[], false)?;
    assert!(swept.objects > 0);
    assert!(blobs.join(&keep_blob).is_file());
    assert!(blobs.join(&withdrawn_blob).is_file());
    assert!(!blobs.join(&retired_blob).is_file());
    assert!(!f.repo.join("catalogs").join(&before_withdraw).is_file());

    // The repository still verifies cleanly and a repeat GC is a no-op.
    mirror_release::verify_objects(&f.repo, "canopa", &f.trust, None)?;
    let repeat = mirror_release::gc_repository(&f.repo, "canopa", &f.trust, &[], false)?;
    assert_eq!(repeat.objects, 0);
    assert_eq!(repeat.bytes, 0);

    // Rejects running GC against a TUF mirror cache directory.
    let mirror_cache = f.dir.path().join("mirror-cache");
    fs::create_dir_all(mirror_cache.join(".tuf"))?;
    let err =
        mirror_release::gc_repository(&mirror_cache, "canopa", &f.trust, &[], true).unwrap_err();
    assert!(format!("{err:#}").contains("prune-cache"), "{err:#}");
    Ok(())
}
