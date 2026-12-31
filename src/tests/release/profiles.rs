//! Signed release profiles: selecting, replaying, phasing, and upgrading
//! a signed composition, and signed renames.

use super::*;

#[test]
fn signed_profiles_select_packages_for_each_target_architecture() -> Result<()> {
    let f = Fixture::new()?;
    let seed = Fixture::new()?;
    let payload = "usr/lib/runtime";
    let publish_runtime =
        |fixture: &Fixture, publisher: &str, arch: &str, version: &str| -> Result<()> {
            fixture.file(payload, arch, "0644", "")?;
            let manifest = crate::generate_manifest_for_architecture(
                &fixture.proto,
                publisher,
                "library/runtime",
                version,
                "root",
                "root",
                Some(arch),
            )?;
            fs::write(&fixture.recipe, manifest)?;
            fixture.trust_publisher(publisher)?;
            publish(
                &fixture.repo,
                &fixture.proto,
                &fixture.recipe,
                &fixture.private,
            )?;
            Ok(())
        };
    publish_runtime(&f, "canopa", "x86_64", "2.0.0-0")?;
    publish_runtime(&seed, "seed", "aarch64", "1.0.0-0")?;
    f.package(
        "desktop/session",
        "1.0.0-0",
        "    require \"library/runtime\"\n".to_owned(),
    )?;
    let base = fs::read_to_string(f.repo.join("current"))?;
    let seed_pin = fs::read_to_string(seed.repo.join("current"))?;
    let profile = |arch, root| {
        format!(
            r#"    profile "{arch}" architecture="{arch}" {{
        package "{root}"
        publisher "seed" catalog-sha256={:?} {{
            repository {:?}
            trust-root {:?}
        }}
    }}
"#,
            seed_pin.trim(),
            seed.repo,
            seed.trust
        )
    };
    let publish_profiles = |arm_root| -> Result<String> {
        fs::write(
            f.repo.join("publish-policy.kdl"),
            format!(
                "schema-version 1 kind=\"publish-policy\"\npublisher \"canopa\" {{\n    builder-key \"unused.der\"\n{}{}\n}}\n",
                profile("x86_64", "desktop/session"),
                profile("aarch64", arm_root),
            ),
        )?;
        let release = f.dir.path().join("release.kdl");
        fs::write(
            &release,
            format!(
                "schema-version 1 kind=\"publish-release\"\nrelease \"canopa\" base-sha256={:?} refresh-profiles=#true\n",
                base.trim(),
            ),
        )?;
        publish_release(&f.repo, &f.private, &release)
    };
    let error = publish_profiles("library/runtime").unwrap_err();
    assert!(format!("{error:#}").contains("profile package library/runtime is unavailable"));
    assert_eq!(fs::read_to_string(f.repo.join("current"))?, base);
    let release = publish_profiles("desktop/session")?;

    let expires = Timestamp::now().checked_add(jiff::Span::new().hours(24))?;
    let mirror = |fixture: &Fixture, publisher| -> Result<(PathBuf, Url, Url)> {
        let root = fixture.dir.path().join("root.json");
        let key = fixture.dir.path().join("tuf.der");
        let mirror = fixture.dir.path().join("mirror");
        sign_root(&root, &key, None)?;
        fixture.sign_publisher_release(&mirror, 1, expires, &root, &key, publisher)?;
        Ok((
            root,
            Url::from_directory_path(mirror.join("metadata")).unwrap(),
            Url::from_directory_path(mirror.join("targets")).unwrap(),
        ))
    };
    let (root, metadata, targets) = mirror(&f, "canopa")?;
    let (seed_root, seed_metadata, seed_targets) = mirror(&seed, "seed")?;
    for (arch, expected, incompatible) in [
        (
            "x86_64",
            "cps://canopa/library/runtime@2.0.0-0",
            "cps://seed/library/runtime",
        ),
        (
            "aarch64",
            "cps://seed/library/runtime@1.0.0-0",
            "cps://canopa/library/runtime",
        ),
    ] {
        let work = f.dir.path().join(arch);
        fs::create_dir(&work)?;
        let config = work.join("image.kdl");
        fs::write(
            &config,
            format!(
                r#"schema-version 1 kind="image-config"
architecture "{arch}"
release-profile "{arch}"
publisher "canopa" {{ repository "canopa"; trust-root {:?}; }}
publisher "seed" {{ repository "seed"; trust-root {:?}; }}
mirror "canopa" root={root:?} metadata="{metadata}" targets="{targets}"
mirror "seed" root={seed_root:?} metadata="{seed_metadata}" targets="{seed_targets}"
"#,
                f.trust, seed.trust,
            ),
        )?;
        assert_eq!(mirror_release::sync_profile(&config, true)?, release);
        let image = work.join("image");
        create_configured_image(&image, &config)?;
        let available = list_packages(&image, Scope::AllAvailableVersions)?;
        let matches = available
            .iter()
            .filter(|row| row.name == "library/runtime")
            .map(|row| row.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(matches, [expected]);
        assert!(package_manifest(&image, incompatible, true).is_err());
        let manifest = parse_manifest(&package_manifest(&image, expected, true)?)?;
        assert_eq!(manifest.architecture.as_deref(), Some(arch));
        assert!(
            plan(
                &image,
                Request::Install {
                    packages: vec![incompatible.to_owned()]
                }
            )
            .is_err()
        );
        let install = plan(&image, Request::InstallProfile)?;
        fetch_plan(&image, &install)?;
        apply(&image, &install)?;
        assert_eq!(fs::read_to_string(image.join(payload))?, arch);
        assert!(verify(&image)?.iter().all(|finding| !finding.is_error));
    }
    Ok(())
}

#[test]
fn release_profiles_pin_latest_roots_and_use_image_facets() -> Result<()> {
    let f = Fixture::new()?;
    f.package(
        "desktop/compositor",
        "1.0.0-0",
        f.file(MANPAGE, "base documentation", "0644", "facet=\"doc.man\"")?,
    )?;
    f.package(
        "desktop/compositor",
        "2.0.0-0",
        dependency("require", "library/unavailable", "1.0.0-0"),
    )?;
    f.package(
        "desktop/manual",
        "1.0.0-0",
        f.file(MANPAGE, "shared documentation", "0644", "")?,
    )?;
    f.package("test/retire", "1.0.0-0", String::new())?;
    let old = fs::read_to_string(f.repo.join("current"))?;
    let id = "cps://canopa/test/retire@1.0.0-0";
    let write_policy = |root: &str, docs: bool| {
        fs::write(
            f.repo.join("publish-policy.kdl"),
            format!(
                "schema-version 1 kind=\"publish-policy\"\npublisher \"canopa\" {{\n    builder-key \"builder.der\"\n    profile \"desktop\" architecture=\"x86_64\" {{\n        package {root:?}\n        package \"desktop/manual\"\n        facet \"doc.man\" #{docs}\n    }}\n}}\n",
            ),
        )
    };

    write_policy("desktop/compositor", false)?;
    let error = withdraw_package(&f.repo, &f.private, id).unwrap_err();
    assert!(format!("{error:#}").contains("library/unavailable"));
    assert_eq!(fs::read_to_string(f.repo.join("current"))?, old);

    write_policy("desktop/compositor@1.0.0-0", true)?;
    let error = withdraw_package(&f.repo, &f.private, id).unwrap_err();
    assert!(format!("{error:#}").contains(MANPAGE));
    assert_eq!(fs::read_to_string(f.repo.join("current"))?, old);

    write_policy("desktop/compositor@1.0.0-0", false)?;
    withdraw_package(&f.repo, &f.private, id)?;
    assert!(list_withdrawals(&f.repo, "canopa", &f.trust)?.contains_key(id));
    Ok(())
}

#[test]
fn signed_composition_replays_only_its_manifest_digests() -> Result<()> {
    let f = Fixture::new()?;
    for version in ["1.0.0-0", "2.0.0-0"] {
        f.package(
            "library/runtime",
            version,
            "    provides \"cap/desktop-runtime\"\n".into(),
        )?;
    }
    f.package(
        "desktop/compositor",
        "1.0.0-0",
        "    require-capability \"cap/desktop-runtime\"\n".into(),
    )?;
    let release = snapshot(&f.repo, "canopa", &read_trust_root(&f.trust)?, None)?;
    let version = "1.0.0-0".parse()?;
    let composition = release
        .packages
        .iter()
        .filter(|package| package.manifest.version == version)
        .map(|package| (package.manifest.name.clone(), package.sha256.clone()))
        .collect();
    let profile = crate::repo::ReleaseProfile {
        architecture: "x86_64".to_owned(),
        facets: BTreeMap::new(),
        facet_overrides: BTreeSet::new(),
        companions: Vec::new(),
        roots: BTreeMap::from([("desktop/compositor".to_owned(), version)]),
        composition,
        elf_library_dirs: Vec::new(),
        elf_symbol_versions: false,
        elf_require_declarations: false,
        rollout_percentage: None,
        advisories: Vec::new(),
    };
    let mut candidates = crate::plan::CandidateSet {
        packages: release.packages,
        obsoletions: BTreeMap::new(),
    };
    let installed = candidates.replay(&profile)?;
    let locked = &profile.composition["library/runtime"];
    assert_eq!(&installed["library/runtime"].published.sha256, locked);
    let mut incomplete = profile.clone();
    incomplete.composition.remove("library/runtime");
    let error = candidates.replay(&incomplete).unwrap_err();
    assert!(format!("{error:#}").contains("missing a provider for capability cap/desktop-runtime"));
    candidates
        .packages
        .retain(|package| &package.sha256 != locked);
    let error = candidates.replay(&profile).unwrap_err();
    assert!(
        format!("{error:#}").contains("signed profile package library/runtime"),
        "{error:#}"
    );
    f.create()?;
    let error = plan(&f.root, Request::InstallProfile).unwrap_err();
    assert!(format!("{error:#}").contains("requires a configured signed release profile"));
    Ok(())
}

#[test]
fn phased_profile_updates_defer_widen_and_allow_a_saved_override() -> Result<()> {
    use crate::{
        PhasedUpdateDeferred, PlanOptions, boot::stage_directory_copy as stage_boot_environment,
    };

    let f = Fixture::new()?;
    let companion = Fixture::new()?;
    let mut pins = Vec::new();
    for version in ["1.0.0-0", "2.0.0-0"] {
        companion.package_as("seed", "library/runtime", version, String::new())?;
        pins.push(fs::read_to_string(companion.repo.join("current"))?);
        f.package(
            "desktop/base",
            version,
            dependency("require", "library/runtime", version),
        )?;
    }
    for name in ["test/one", "test/two"] {
        f.package(name, "1.0.0-0", String::new())?;
    }
    let release = f.dir.path().join("refresh.kdl");
    let publish_profile = |version: &str, pin: &str, percentage: u8| -> Result<String> {
        let advisory = if version == "2.0.0-0" && percentage == 0 {
            r#"advisory "CPS-TEST-1" package="library/runtime" affected="<2.0.0-0" summary="Runtime security fix" action="Restart clients""#
        } else {
            ""
        };
        fs::write(
            f.repo.join("publish-policy.kdl"),
            format!(
                r#"schema-version 1 kind="publish-policy"
publisher "canopa" {{
    builder-key "unused.der"
    profile "desktop" architecture="x86_64" rollout-percentage={percentage} {{
        package "desktop/base@{version}"
        {advisory}
        publisher "seed" catalog-sha256={:?} {{ repository {:?}; trust-root {:?}; }}
    }}
}}
"#,
                pin.trim(),
                companion.repo,
                companion.trust,
            ),
        )?;
        let base = fs::read_to_string(f.repo.join("current"))?;
        fs::write(
            &release,
            format!(
                "schema-version 1 kind=\"publish-release\"\nrelease \"canopa\" base-sha256={:?} refresh-profiles=#true\n",
                base.trim()
            ),
        )?;
        publish_release(&f.repo, &f.private, &release)
    };
    let baseline = publish_profile("1.0.0-0", &pins[0], 100)?;
    assert!(publish_profile("2.0.0-0", &pins[1], 101).is_err());
    assert_eq!(fs::read_to_string(f.repo.join("current"))?.trim(), baseline);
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
            f.repo, f.trust, companion.repo, companion.trust,
        ),
    )?;
    create_configured_image(&f.root, &config)?;
    apply(&f.root, &plan(&f.root, Request::InstallProfile)?)?;

    let paused = publish_profile("2.0.0-0", &pins[1], 0)?;
    let deferred = |root: &Path| {
        plan(root, Request::Update)
            .unwrap_err()
            .downcast::<PhasedUpdateDeferred>()
    };
    let initial = deferred(&f.root)?;
    assert_eq!(initial.catalog, paused);
    assert_eq!(initial.percentage, 0);
    let mut advisories = Vec::new();
    let mut held_back = Vec::new();
    let error = crate::plan::inspect_update(
        &f.root,
        crate::plan::UpdateDiagnostics {
            held_back: &mut held_back,
            explain: None,
            advisories: Some(&mut advisories),
        },
        Default::default(),
    )
    .unwrap_err();
    assert!(error.downcast_ref::<PhasedUpdateDeferred>().is_some());
    assert_eq!(advisories.len(), 1);
    assert_eq!(advisories[0].publisher, "seed");
    assert_eq!(advisories[0].fixed.as_ref().unwrap().to_string(), "2.0.0-0");
    let boot_one = f.dir.path().join("boot-one");
    let boot_two = f.dir.path().join("boot-two");
    for (source, target, package) in [
        (&f.root, &boot_one, "test/one"),
        (&boot_one, &boot_two, "test/two"),
    ] {
        let local = plan(
            source,
            Request::Install {
                packages: vec![package.into()],
            },
        )?;
        stage_boot_environment(source, target, &local)?;
    }
    assert_eq!(deferred(&boot_two)?.cohort, initial.cohort);

    let fresh = f.dir.path().join("fresh");
    create_configured_image(&fresh, &config)?;
    apply(&fresh, &plan(&fresh, Request::InstallProfile)?)?;
    assert!(!plan(&fresh, Request::Update)?.has_changes());
    crate::plan::inspect_update(
        &fresh,
        crate::plan::UpdateDiagnostics {
            held_back: &mut held_back,
            explain: None,
            advisories: Some(&mut advisories),
        },
        Default::default(),
    )?;
    assert!(advisories.is_empty());

    let options = PlanOptions {
        force_phased_update: true,
        ..PlanOptions::default()
    };
    let packages = vec!["desktop/base".into()];
    let freeze = plan(
        &f.root,
        Request::Freeze {
            packages: packages.clone(),
            reason: None,
        },
    )?;
    apply(&f.root, &freeze)?;
    let error = crate::plan::plan(&f.root, Request::Update, options).unwrap_err();
    assert!(format!("{error:#}").contains("frozen at 1.0.0-0"));
    let unfreeze = plan(&f.root, Request::Unfreeze { packages })?;
    apply(&f.root, &unfreeze)?;

    let forced = crate::plan::plan(&f.root, Request::Update, options)?;
    let saved = serde_json::to_value(&forced)?;
    let mut without_override = saved.clone();
    without_override
        .as_object_mut()
        .unwrap()
        .remove("force_phased_update");
    assert!(
        apply(&f.root, &serde_json::from_value(without_override)?)
            .unwrap_err()
            .downcast_ref::<PhasedUpdateDeferred>()
            .is_some()
    );
    apply(&f.root, &serde_json::from_value(saved)?)?;
    let history = crate::transaction_history(&f.root, 1)?;
    assert!(history[0].details.as_ref().unwrap().force_phased_update);
    assert!(!plan(&f.root, Request::Update)?.has_changes());

    if initial.cohort > 0 {
        publish_profile("2.0.0-0", &pins[1], initial.cohort)?;
        assert_eq!(deferred(&boot_two)?.cohort, initial.cohort);
    }
    let widened = publish_profile("2.0.0-0", &pins[1], initial.cohort + 1)?;
    let (_, profile) = crate::repo::release_profile(
        &f.repo,
        "canopa",
        &read_trust_root(&f.trust)?,
        Some(&widened),
        "desktop",
    )?;
    assert_eq!(profile.advisories.len(), 1);
    assert_eq!(profile.advisories[0].id, "CPS-TEST-1");
    apply(&boot_two, &plan(&boot_two, Request::Update)?)?;
    for root in [&f.root, &boot_two, &fresh] {
        let installed = list_packages(root, Scope::Installed)?;
        for name in ["desktop/base", "library/runtime"] {
            assert!(
                installed
                    .iter()
                    .any(|row| row.name == name && row.id.ends_with("@2.0.0-0"))
            );
        }
        assert!(verify(root)?.is_empty());
    }
    Ok(())
}

/// An independently published package beside a signed OS profile: a freeze
/// keeps it out of profile upgrades, the profile protects the OS from a
/// targeted install, installed packages stay with their publisher, and each
/// saved plan lists every package it changes and the build it selects.
#[test]
fn independent_packages_and_profile_upgrades_change_only_what_the_plan_lists() -> Result<()> {
    use crate::{add_publisher, transaction_status};

    let f = Fixture::new()?;
    let fleet = Fixture::new()?;
    for version in ["1.0.0-0", "2.0.0-0", "3.0.0-0"] {
        f.package("library/runtime", version, String::new())?;
        f.package(
            "desktop/base",
            version,
            dependency("require", "library/runtime", version),
        )?;
    }
    let agent = |version: &str, requires: String| {
        fleet.package_as("fleet", "fleet/agent", version, requires)
    };
    agent("1.0.0-0", "    require \"library/runtime\"\n".into())?;
    // The OS publisher also offers the agent; the installed source isolates it.
    f.package(
        "fleet/agent",
        "2.0.0-0",
        dependency("require", "library/runtime", "2.0.0-0"),
    )?;
    let release = f.dir.path().join("refresh.kdl");
    let publish_profile = |version: &str| -> Result<String> {
        fs::write(
            f.repo.join("publish-policy.kdl"),
            format!(
                "schema-version 1 kind=\"publish-policy\"\npublisher \"canopa\" {{\n    builder-key \"unused.der\"\n    profile \"desktop\" architecture=\"x86_64\" {{ package \"desktop/base@{version}\"; }}\n}}\n"
            ),
        )?;
        let base = fs::read_to_string(f.repo.join("current"))?;
        fs::write(
            &release,
            format!(
                "schema-version 1 kind=\"publish-release\"\nrelease \"canopa\" base-sha256={:?} refresh-profiles=#true\n",
                base.trim()
            ),
        )?;
        publish_release(&f.repo, &f.private, &release)
    };
    publish_profile("1.0.0-0")?;
    let config = f.dir.path().join("image.kdl");
    fs::write(
        &config,
        format!(
            "schema-version 1 kind=\"image-config\"\narchitecture \"x86_64\"\nrelease-profile \"desktop\"\npublisher \"canopa\" {{ repository {:?}; trust-root {:?}; }}\n",
            f.repo, f.trust
        ),
    )?;
    create_configured_image(&f.root, &config)?;
    apply(&f.root, &plan(&f.root, Request::InstallProfile)?)?;
    add_publisher(&f.root, "fleet", &fleet.repo, &fleet.trust)?;
    let install = |package: &str| Request::Install {
        packages: vec![package.into()],
    };
    let first = plan(&f.root, install("cps://fleet/fleet/agent"))?;
    let selected = |plan: &Plan| -> Result<BTreeMap<String, String>> {
        Ok(serde_json::from_value(
            serde_json::to_value(plan)?["selected"].take(),
        )?)
    };
    let agent_build = selected(&first)?["fleet/agent"].clone();
    apply(&f.root, &first)?;
    let agent_packages = vec!["fleet/agent".to_owned()];
    let freeze = || Request::Freeze {
        packages: agent_packages.clone(),
        reason: Some("approved separately".into()),
    };
    let unfreeze = || Request::Unfreeze {
        packages: agent_packages.clone(),
    };
    let changed = |plan: &Plan| -> Vec<String> {
        plan.package_changes()
            .iter()
            .map(|change| change.name.clone())
            .collect()
    };
    let agent_version = || -> Result<String> {
        let installed = list_packages(&f.root, Scope::Installed)?;
        let row = installed.iter().find(|row| row.name == "fleet/agent");
        Ok(row
            .context("missing agent")?
            .id
            .rsplit('@')
            .next()
            .unwrap()
            .to_owned())
    };
    let revision = || -> Result<u64> { Ok(transaction_status(&f.root)?.revision) };

    // A profile upgrade also upgrades explicitly installed packages, whichever
    // publisher they come from, unless a freeze pins them.
    agent(
        "2.0.0-0",
        dependency("require", "library/runtime", "2.0.0-0"),
    )?;
    publish_profile("2.0.0-0")?;
    let unpinned = plan(&f.root, Request::Update)?;
    assert_eq!(
        changed(&unpinned),
        ["desktop/base", "fleet/agent", "library/runtime"]
    );
    apply(&f.root, &plan(&f.root, freeze())?)?;
    let upgrade = plan(&f.root, Request::Update)?;
    assert_eq!(upgrade.request, Request::UpdateProfile);
    assert_eq!(changed(&upgrade), ["desktop/base", "library/runtime"]);
    assert!(upgrade.package_changes().iter().all(|change| {
        change.publisher.as_deref() == Some("canopa") && change.to.as_deref() == Some("2.0.0-0")
    }));
    assert_eq!(selected(&upgrade)?["fleet/agent"], agent_build);
    apply(&f.root, &upgrade)?;
    assert_eq!(agent_version()?, "1.0.0-0");

    // A targeted install changes only the requested package. The agent stays
    // frozen until the operator lifts the freeze.
    let error = plan(&f.root, install("fleet/agent@2.0.0-0")).unwrap_err();
    assert!(format!("{error:#}").contains("frozen at 1.0.0-0"));
    apply(&f.root, &plan(&f.root, unfreeze())?)?;
    let targeted = plan(&f.root, install("fleet/agent@2.0.0-0"))?;
    assert_eq!(changed(&targeted), ["fleet/agent"]);
    assert!(matches!(targeted.request, Request::Install { .. }));
    let change = &targeted.package_changes()[0];
    assert_eq!(
        (
            change.publisher.as_deref(),
            change.from.as_deref(),
            change.to.as_deref()
        ),
        (Some("fleet"), Some("1.0.0-0"), Some("2.0.0-0"))
    );
    let mut unchanged = selected(&targeted)?;
    assert_ne!(unchanged.remove("fleet/agent").unwrap(), agent_build);
    let mut applied = selected(&upgrade)?;
    applied.remove("fleet/agent");
    assert_eq!(unchanged, applied);

    // A plan saved before another change is stale and changes nothing.
    apply(&f.root, &plan(&f.root, freeze())?)?;
    let before = revision()?;
    let error = apply(&f.root, &targeted).unwrap_err();
    assert!(format!("{error:#}").contains("stale plan"));
    assert_eq!((revision()?, agent_version()?), (before, "1.0.0-0".into()));
    apply(&f.root, &plan(&f.root, unfreeze())?)?;
    apply(&f.root, &plan(&f.root, install("fleet/agent@2.0.0-0"))?)?;
    apply(&f.root, &plan(&f.root, freeze())?)?;
    assert_eq!(agent_version()?, "2.0.0-0");

    // A dependency the signed profile protects cannot move for the agent,
    // and a frozen agent stops a profile upgrade it conflicts with.
    agent(
        "3.0.0-0",
        dependency("require", "library/runtime", "1.0.0-0"),
    )?;
    apply(&f.root, &plan(&f.root, unfreeze())?)?;
    let error = plan(&f.root, install("fleet/agent@3.0.0-0")).unwrap_err();
    assert!(format!("{error:#}").contains("cannot satisfy package constraints"));
    apply(&f.root, &plan(&f.root, freeze())?)?;
    publish_profile("3.0.0-0")?;
    let before = revision()?;
    let error = plan(&f.root, Request::Update).unwrap_err();
    assert!(format!("{error:#}").contains("freezes: fleet/agent@2.0.0-0"));
    assert_eq!((revision()?, agent_version()?), (before, "2.0.0-0".into()));

    Ok(())
}

/// Local requests follow the profile publisher's publications that keep the
/// applied release and every installed package. Otherwise they keep the
/// applied profile, read from the image's archived catalogs, so a targeted
/// install from another publisher leaves the image lockable; the target's
/// withdrawals still apply, pinned in the plan, and `cps policy` reads what
/// the planner reads. The next upgrade applies the newer publication.
#[test]
fn local_installs_keep_the_applied_profile_publication() -> Result<()> {
    use crate::{add_publisher, query::package_policy};

    let f = Fixture::new()?;
    let fleet = Fixture::new()?;
    for version in ["1.0.0-0", "2.0.0-0"] {
        f.package("desktop/base", version, String::new())?;
    }
    for name in [
        "desktop/extra",
        "desktop/gone",
        "desktop/late",
        "desktop/more",
        "desktop/old",
        "desktop/unused",
    ] {
        f.package(name, "1.0.0-0", String::new())?;
    }
    let agent = |version: &str| {
        fleet.package_as(
            "fleet",
            "fleet/agent",
            version,
            "    require \"desktop/base\"\n".into(),
        )
    };
    agent("1.0.0-0")?;
    let release = f.dir.path().join("refresh.kdl");
    let publish_profile = |version: &str, withdraw: &str| -> Result<String> {
        fs::write(
            f.repo.join("publish-policy.kdl"),
            format!(
                "schema-version 1 kind=\"publish-policy\"\npublisher \"canopa\" {{\n    builder-key \"unused.der\"\n    profile \"desktop\" architecture=\"x86_64\" {{ package \"desktop/base@{version}\"; }}\n}}\n"
            ),
        )?;
        let base = fs::read_to_string(f.repo.join("current"))?;
        let withdrawals = if withdraw.is_empty() {
            String::new()
        } else {
            format!(" {{ withdraw {withdraw:?}; }}")
        };
        fs::write(
            &release,
            format!(
                "schema-version 1 kind=\"publish-release\"\nrelease \"canopa\" base-sha256={:?} refresh-profiles=#true{withdrawals}\n",
                base.trim()
            ),
        )?;
        publish_release(&f.repo, &f.private, &release)?;
        Ok(fs::read_to_string(f.repo.join("current"))?
            .trim()
            .to_owned())
    };
    publish_profile("1.0.0-0", "")?;
    let config = f.dir.path().join("image.kdl");
    fs::write(
        &config,
        format!(
            "schema-version 1 kind=\"image-config\"\narchitecture \"x86_64\"\nrelease-profile \"desktop\"\npublisher \"canopa\" {{ repository {:?}; trust-root {:?}; }}\n",
            f.repo, f.trust
        ),
    )?;
    create_configured_image(&f.root, &config)?;
    apply(&f.root, &plan(&f.root, Request::InstallProfile)?)?;
    add_publisher(&f.root, "fleet", &fleet.repo, &fleet.trust)?;
    let install = |package: &str| Request::Install {
        packages: vec![package.into()],
    };
    apply(&f.root, &plan(&f.root, install("cps://fleet/fleet/agent"))?)?;
    let changed = |plan: &Plan| -> Vec<String> {
        plan.package_changes()
            .iter()
            .map(|change| change.name.clone())
            .collect()
    };
    let locked_catalog = || -> Result<String> {
        let lock = crate::capture_image_lock(&f.root)?;
        Ok(lock.publishers[0].catalog.clone())
    };
    let withdrawn = |name: &str| -> Result<bool> {
        let selector = format!("cps://canopa/{name}@1.0.0-0");
        let error = plan(&f.root, install(&selector)).unwrap_err();
        let policy = package_policy(&f.root, name, false)?;
        Ok(format!("{error:#}").contains("was withdrawn")
            && policy.publishers[0].candidates.is_empty())
    };
    let target = || -> Result<Option<String>> {
        let policy = package_policy(&f.root, "desktop/base", false)?;
        Ok(policy.target_manifest)
    };

    // Plan an install that changes only the requested package.
    let local = |package: &str| -> Result<Plan> {
        let plan = plan(&f.root, install(package))?;
        assert_eq!(
            changed(&plan),
            [crate::model::PackageSpec::parse(package)?.name]
        );
        Ok(plan)
    };
    apply(&f.root, &local("desktop/old")?)?;

    // A publication that keeps the release and the installed packages applies
    // at once, with its withdrawal, and the next change records its catalog.
    let applied = publish_profile("1.0.0-0", "cps://canopa/desktop/unused@1.0.0-0")?;
    assert!(withdrawn("desktop/unused")?);
    apply(&f.root, &local("desktop/extra")?)?;
    assert_eq!(locked_catalog()?, applied);
    let applied_base = target()?;

    // One that withdraws an installed package leaves the checkpoint where the
    // composition is valid, and the plan pins the withdrawal's catalog.
    let pruned = publish_profile("1.0.0-0", "cps://canopa/desktop/old@1.0.0-0")?;
    let more = local("desktop/more")?;
    assert_eq!(more.catalogs["canopa"], pruned);
    apply(&f.root, &more)?;
    assert_eq!(locked_catalog()?, applied);

    // One that changes the release waits for the upgrade, though its
    // withdrawal applies now, and `cps policy` reads the kept profile. A
    // saved plan applies the withdrawals it pinned, and local requests no
    // longer need the applied catalog cached.
    let newer = publish_profile("2.0.0-0", "cps://canopa/desktop/gone@1.0.0-0")?;
    let late = local("desktop/late")?;
    let newest = publish_profile("2.0.0-0", "cps://canopa/desktop/late@1.0.0-0")?;
    agent("2.0.0-0")?;
    fs::remove_file(f.repo.join("catalogs").join(&applied))?;
    assert_eq!(late.catalogs["canopa"], newer);
    apply(&f.root, &late)?;
    let targeted = local("cps://fleet/fleet/agent@2.0.0-0")?;
    assert_eq!(targeted.catalogs["canopa"], newest);
    apply(&f.root, &targeted)?;
    assert_eq!(locked_catalog()?, applied);
    assert!(withdrawn("desktop/gone")? && withdrawn("desktop/late")?);
    assert_eq!(target()?, applied_base);

    // The newest catalog withdraws two installed packages, which a lock of
    // the upgraded image would refuse.
    let remove = Request::Remove {
        packages: vec!["desktop/late".into(), "desktop/old".into()],
    };
    apply(&f.root, &plan(&f.root, remove)?)?;
    let upgrade = plan(&f.root, Request::Update)?;
    assert_eq!(upgrade.request, Request::UpdateProfile);
    assert_eq!(changed(&upgrade), ["desktop/base"]);
    apply(&f.root, &upgrade)?;
    assert_eq!(locked_catalog()?, newest);
    assert_ne!(target()?, applied_base);
    Ok(())
}

#[test]
fn release_identity_survives_a_wider_rollout_and_follows_the_composition() -> Result<()> {
    use crate::{
        PhasedUpdateDeferred, PlanOptions,
        plan::{ReleaseEligibility, release_target},
        transaction_status, widen_rollout,
    };

    let f = Fixture::new()?;
    let companion = Fixture::new()?;
    companion.package_as("seed", "library/runtime", "1.0.0-0", String::new())?;
    let pin = fs::read_to_string(companion.repo.join("current"))?;
    for version in ["1.0.0-0", "2.0.0-0", "3.0.0-0"] {
        f.package(
            "desktop/base",
            version,
            dependency("require", "library/runtime", "1.0.0-0"),
        )?;
    }
    let release = f.dir.path().join("refresh.kdl");
    let publish_profile = |version: &str, rollout: Option<u8>| -> Result<String> {
        let rollout = rollout.map_or_else(String::new, |rollout| {
            format!(" rollout-percentage={rollout}")
        });
        fs::write(
            f.repo.join("publish-policy.kdl"),
            format!(
                r#"schema-version 1 kind="publish-policy"
publisher "canopa" {{
    builder-key "unused.der"
    profile "desktop" architecture="x86_64"{rollout} {{
        package "desktop/base@{version}"
        publisher "seed" catalog-sha256={:?} {{ repository {:?}; trust-root {:?}; }}
    }}
}}
"#,
                pin.trim(),
                companion.repo,
                companion.trust,
            ),
        )?;
        let base = fs::read_to_string(f.repo.join("current"))?;
        fs::write(
            &release,
            format!(
                "schema-version 1 kind=\"publish-release\"\nrelease \"canopa\" base-sha256={:?} refresh-profiles=#true\n",
                base.trim()
            ),
        )?;
        publish_release(&f.repo, &f.private, &release)
    };
    let baseline = publish_profile("1.0.0-0", None)?;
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
            f.repo, f.trust, companion.repo, companion.trust,
        ),
    )?;
    create_configured_image(&f.root, &config)?;
    let install = plan(&f.root, Request::InstallProfile)?;
    let installed = install.release.clone().unwrap();
    apply(&f.root, &install)?;
    assert_eq!(
        transaction_status(&f.root)?.release.as_ref(),
        Some(&installed)
    );
    assert_eq!(
        (installed.publisher.as_str(), installed.profile.as_str()),
        ("canopa", "desktop")
    );
    assert_eq!(installed.architecture, "x86_64");
    assert_eq!(installed.publication.catalog, baseline);
    assert_eq!(installed.publication.rollout_percentage, 100);
    assert_eq!(installed.roots["desktop/base"].to_string(), "1.0.0-0");
    assert_eq!(
        installed.packages.keys().collect::<Vec<_>>(),
        ["desktop/base", "library/runtime"]
    );
    assert_eq!(installed.companions["seed"], pin.trim());
    let target = |root: &Path| release_target(root).map(Option::unwrap);
    assert_eq!(target(&f.root)?.eligibility, ReleaseEligibility::Installed);

    // Eligibility agrees with the planner without applying anything.
    let five = publish_profile("2.0.0-0", Some(5))?;
    let at_five = target(&f.root)?;
    assert_ne!(at_five.release.identity, installed.identity);
    assert_eq!(at_five.release.publication.catalog, five);
    assert_eq!(at_five.release.publication.rollout_percentage, 5);
    let planned = |root: &Path| match plan(root, Request::Update) {
        Ok(_) => Ok(ReleaseEligibility::Eligible),
        Err(error) if error.is::<PhasedUpdateDeferred>() => Ok(ReleaseEligibility::Deferred),
        Err(error) => Err(error),
    };
    assert_eq!(at_five.eligibility, planned(&f.root)?);

    // Widening keeps the identity and changes only the publication.
    let widened = widen_rollout(&f.repo, "canopa", &f.private, &five, "desktop", 25)?;
    let at_25 = target(&f.root)?;
    assert_eq!(at_25.release.identity, at_five.release.identity);
    assert_ne!(at_25.release.publication.catalog, five);
    assert_eq!(at_25.release.publication.catalog, widened);
    assert!(at_25.release.publication.sequence > at_five.release.publication.sequence);
    assert_eq!(at_25.release.publication.rollout_percentage, 25);
    assert_eq!(at_25.eligibility, planned(&f.root)?);

    // A saved plan carries the target it resolves, checked again on apply.
    let options = PlanOptions {
        force_phased_update: true,
        ..PlanOptions::default()
    };
    let upgrade = crate::plan::plan(&f.root, Request::Update, options)?;
    assert_eq!(upgrade.release.as_ref(), Some(&at_25.release));
    let mut tampered = serde_json::to_value(&upgrade)?;
    tampered["release"]["publication"]["rollout_percentage"] = 100.into();
    assert!(
        format!(
            "{:#}",
            apply(&f.root, &serde_json::from_value(tampered)?).unwrap_err()
        )
        .contains("saved plan differs from the verified plan")
    );
    apply(&f.root, &upgrade)?;
    assert_eq!(
        transaction_status(&f.root)?.release.as_ref(),
        Some(&at_25.release)
    );
    assert_eq!(target(&f.root)?.eligibility, ReleaseEligibility::Installed);

    // Widening an installed composition is no work.
    widen_rollout(&f.repo, "canopa", &f.private, &widened, "desktop", 50)?;
    let at_50 = target(&f.root)?;
    assert_eq!(at_50.eligibility, ReleaseEligibility::Installed);
    assert_eq!(at_50.release.publication.rollout_percentage, 50);
    let noop = plan(&f.root, Request::Update)?;
    assert!(noop.release.is_none() && !noop.changes_image());
    assert_eq!(
        transaction_status(&f.root)?.release.as_ref(),
        Some(&at_25.release)
    );

    // A new build is a new identity.
    publish_profile("3.0.0-0", Some(50))?;
    assert_ne!(target(&f.root)?.release.identity, at_25.release.identity);
    Ok(())
}

#[test]
fn signed_profiles_include_recommendations_in_the_published_composition() -> Result<()> {
    let f = Fixture::new()?;
    f.package("desktop/help", "1.0.0-0", String::new())?;
    f.package(
        "desktop/base",
        "1.0.0-0",
        "    recommends \"desktop/help\"\n".into(),
    )?;
    fs::write(
        f.repo.join("publish-policy.kdl"),
        r#"schema-version 1 kind="publish-policy"
publisher "canopa" {
    builder-key "unused.der"
    profile "desktop" architecture="x86_64" {
        package "desktop/base"
    }
}
"#,
    )?;
    let release = f.dir.path().join("refresh.kdl");
    let base = fs::read_to_string(f.repo.join("current"))?;
    fs::write(
        &release,
        format!(
            "schema-version 1 kind=\"publish-release\"\nrelease \"canopa\" base-sha256={:?} refresh-profiles=#true\n",
            base.trim()
        ),
    )?;
    publish_release(&f.repo, &f.private, &release)?;
    let config = f.dir.path().join("image.kdl");
    fs::write(
        &config,
        format!(
            r#"schema-version 1 kind="image-config"
architecture "x86_64"
release-profile "desktop"
publisher "canopa" {{ repository {:?}; trust-root {:?}; }}
"#,
            f.repo, f.trust
        ),
    )?;
    create_configured_image(&f.root, &config)?;
    let install = crate::plan_with_recommends(&f.root, Request::InstallProfile, false)?;
    apply(&f.root, &install)?;
    let help = crate::query::explain_package(&f.root, "desktop/help")?;
    assert_eq!(help.recommenders, ["cps://canopa/desktop/base@1.0.0-0"]);
    assert!(help.profile_name.is_some());
    Ok(())
}

#[test]
fn local_transactions_preserve_the_applied_signed_composition() -> Result<()> {
    let f = Fixture::new()?;
    let seed = Fixture::new()?;
    seed.package_as("seed", "library/z", "1.0.0-0", String::new())?;
    let seed_pointer = seed.repo.join("current");
    let previous = fs::read_to_string(&seed_pointer)?;
    seed.package_as("seed", "library/a", "1.0.0-0", String::new())?;
    let next = fs::read_to_string(seed_pointer)?;
    f.package(
        "desktop/base",
        "1.0.0-0",
        r#"    require-any {
        package "library/a"
        package "library/z"
    }
"#
        .into(),
    )?;
    f.package(
        "desktop/tool",
        "1.0.0-0",
        f.file(COMPOSITOR, "previous", "0755", "")?,
    )?;
    f.package(
        "desktop/tool",
        "2.0.0-0",
        f.file(COMPOSITOR, "next", "0755", "")?,
    )?;
    f.package("library/extra", "1.0.0-0", String::new())?;
    f.package(
        "desktop/addon",
        "1.0.0-0",
        "    require \"library/extra\"\n".into(),
    )?;
    let publish_profile = |version: &str, pin: &str| -> Result<()> {
        fs::write(
            f.repo.join("publish-policy.kdl"),
            format!(
                r#"schema-version 1 kind="publish-policy"
publisher "canopa" {{
    builder-key "unused.der"
    profile "desktop" architecture="x86_64" {{
        package "desktop/base"
        package "desktop/tool@{version}"
        publisher "seed" catalog-sha256={:?} {{
            repository {:?}
            trust-root {:?}
        }}
    }}
}}
"#,
                pin.trim(),
                seed.repo,
                seed.trust
            ),
        )?;
        let release = f.dir.path().join("refresh.kdl");
        let base = fs::read_to_string(f.repo.join("current"))?;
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
    publish_profile("1.0.0-0", &previous)?;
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
    create_configured_image(&f.root, &config)?;
    let install = plan(&f.root, Request::InstallProfile)?;
    let offline = f.repo.with_extension("offline");
    interrupt_apply_at(
        &f.root,
        &f.dir.path().join("install-profile.json"),
        &install,
        COMPOSITOR,
    )?;
    fs::rename(&f.repo, &offline)?;
    apply(&f.root, &install)?;
    assert!(verify(&f.root)?.iter().all(|finding| !finding.is_error));
    fs::rename(&offline, &f.repo)?;

    // The available signed profile can move ahead before the image applies
    // it. Local requests keep reading the applied one, so the companion's
    // newer library/a stays out of reach until the profile update.
    publish_profile("2.0.0-0", &next)?;
    let install = |package: &str| Request::Install {
        packages: vec![package.into()],
    };
    let error = plan(&f.root, install("desktop/tool@2.0.0-0")).unwrap_err();
    assert!(format!("{error:#}").contains("protected by the installed signed profile"));
    let error = plan(&f.root, install("library/a")).unwrap_err();
    assert!(format!("{error:#}").contains("No candidates were found for library/a"));
    let exact = plan(
        &f.root,
        Request::ExactInstall {
            packages: vec!["desktop/addon".into()],
        },
    )?;
    apply(&f.root, &exact)?;
    assert_eq!(fs::read_to_string(f.root.join(COMPOSITOR))?, "previous");
    let installed = list_packages(&f.root, Scope::Installed)?;
    assert_eq!(installed.len(), 5);
    assert!(
        installed
            .iter()
            .any(|row| row.name == "library/z" && row.status == Status::Dependency)
    );

    fs::rename(&f.repo, &offline)?;
    let remove = |name: &str| Request::Remove {
        packages: vec![name.into()],
    };
    for name in ["desktop/tool", "library/z"] {
        let error = plan(&f.root, remove(name)).unwrap_err();
        assert!(format!("{error:#}").contains("protected by the installed signed profile"));
    }
    apply(&f.root, &plan(&f.root, remove("desktop/addon"))?)?;
    apply(&f.root, &plan(&f.root, Request::Autoremove)?)?;
    assert!(package_manifest(&f.root, "library/extra", false).is_err());
    package_manifest(&f.root, "library/z", false)?;

    fs::rename(&offline, &f.repo)?;
    let upgrade = plan(&f.root, Request::Update)?;
    let staged = f.dir.path().join("staged");
    crate::boot::stage_directory_copy(&f.root, &staged, &upgrade)?;
    assert_eq!(fs::read_to_string(staged.join(COMPOSITOR))?, "next");
    assert_eq!(fs::read_to_string(f.root.join(COMPOSITOR))?, "previous");
    fs::rename(&f.repo, &offline)?;
    assert!(plan(&f.root, remove("library/z")).is_err());
    assert!(plan(&staged, remove("library/a")).is_err());
    assert!(package_manifest(&staged, "library/z", false).is_err());
    assert!(verify(&staged)?.iter().all(|finding| !finding.is_error));
    Ok(())
}

#[test]
fn profile_updates_reconcile_defaults_and_keep_operator_roots() -> Result<()> {
    use crate::{
        MarkChoice,
        query::{ProfileRole, explain_package, list_package_intent},
    };

    let f = Fixture::new()?;
    let legacy = "usr/lib/desktop/legacy";
    let default = "usr/share/desktop/default";
    let shared = "library/shared";
    let optional = "desktop/optional";
    let addon = "desktop/addon";
    f.package(
        "library/legacy",
        "1.0.0-0",
        f.file(legacy, "legacy", "0644", "")?,
    )?;
    f.package(shared, "1.0.0-0", String::new())?;
    f.package(optional, "1.0.0-0", String::new())?;
    f.package(addon, "1.0.0-0", dependency("require", shared, "1.0.0-0"))?;
    f.package(
        "desktop/base",
        "1.0.0-0",
        dependency("require", "library/legacy", "1.0.0-0")
            + &dependency("require", shared, "1.0.0-0"),
    )?;
    f.package(
        "desktop/base",
        "2.0.0-0",
        dependency("exclude", "library/legacy", "1.0.0-0"),
    )?;
    f.package(
        "desktop/old-default",
        "1.0.0-0",
        f.file(default, "old", "0644", "")?,
    )?;
    f.package(
        "desktop/new-default",
        "1.0.0-0",
        f.file(default, "new", "0644", "")?,
    )?;
    let publish_profile = |version, defaults: &str| -> Result<()> {
        fs::write(
            f.repo.join("publish-policy.kdl"),
            format!(
                r#"schema-version 1 kind="publish-policy"
publisher "canopa" {{
    builder-key "unused.der"
    profile "desktop" architecture="x86_64" {{
        package "desktop/base@{version}"
        {defaults}
    }}
}}
"#,
            ),
        )?;
        let release = f.dir.path().join("refresh.kdl");
        let base = fs::read_to_string(f.repo.join("current"))?;
        fs::write(
            &release,
            format!(
                "schema-version 1 kind=\"publish-release\"\nrelease \"canopa\" base-sha256={:?} refresh-profiles=#true\n",
                base.trim()
            ),
        )?;
        publish_release(&f.repo, &f.private, &release)?;
        Ok(())
    };
    publish_profile(
        "1.0.0-0",
        "package \"desktop/old-default\"; package \"desktop/optional\"",
    )?;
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
    let exact_root = f.dir.path().join("exact-root");
    for root in [&f.root, &exact_root] {
        create_configured_image(root, &config)?;
        apply(root, &plan(root, Request::InstallProfile)?)?;
        let mut packages = vec![addon.into()];
        if root == &exact_root {
            packages.push(format!("cps://canopa/{optional}@1.0.0-0"));
        }
        apply(root, &plan(root, Request::Install { packages })?)?;
    }
    apply(
        &exact_root,
        &plan(
            &exact_root,
            Request::ExactInstall {
                packages: vec![addon.into()],
            },
        )?,
    )?;
    package_manifest(&exact_root, optional, false)?;

    let offline = f.repo.with_extension("offline");
    fs::rename(&f.repo, &offline)?;
    let mark = |root: &Path, choice| {
        apply(
            root,
            &plan(
                root,
                Request::Mark {
                    choice,
                    packages: vec![optional.into()],
                },
            )?,
        )
    };
    mark(&f.root, MarkChoice::Explicit)?;
    mark(&exact_root, MarkChoice::Explicit)?;
    mark(&exact_root, MarkChoice::Automatic)?;
    for (root, requested) in [(&f.root, true), (&exact_root, false)] {
        let rows = list_package_intent(root)?;
        assert!(
            rows.iter()
                .any(|row| row.id == "cps://canopa/desktop/optional@1.0.0-0"
                    && row.requested == requested
                    && row.profile == ProfileRole::Root)
        );
        assert!(
            rows.iter()
                .any(|row| row.id == "cps://canopa/library/shared@1.0.0-0"
                    && !row.requested
                    && row.profile == ProfileRole::Dependency)
        );
        let profile_root = explain_package(root, "cps://canopa/desktop/optional")?;
        assert_eq!(profile_root.intent.requested, requested);
        assert_eq!(profile_root.intent.profile, ProfileRole::Root);
        assert_eq!(profile_root.profile_name.as_deref(), Some("desktop"));
        assert!(profile_root.dependents.is_empty());
        let dependency = explain_package(root, shared)?;
        assert!(!dependency.intent.requested);
        assert_eq!(dependency.intent.profile, ProfileRole::Dependency);
        assert_eq!(dependency.profile_name.as_deref(), Some("desktop"));
        assert_eq!(
            dependency.dependents,
            [
                "cps://canopa/desktop/addon@1.0.0-0",
                "cps://canopa/desktop/base@1.0.0-0",
            ]
        );
    }
    fs::rename(&offline, &f.repo)?;
    publish_profile("2.0.0-0", "package \"desktop/new-default\"")?;
    let staged = f.dir.path().join("staged");
    let upgrade = plan(&f.root, Request::Update)?;
    assert!(upgrade.summary().contains("Remove library/legacy 1.0.0-0"));
    crate::boot::stage_directory_copy(&f.root, &staged, &upgrade)?;
    assert_eq!(fs::read_to_string(f.root.join(default))?, "old");
    assert!(f.root.join(legacy).is_file());
    let interrupted = plan(&exact_root, Request::Update)?;
    interrupt_apply_at(
        &exact_root,
        &f.dir.path().join("exact-update.json"),
        &interrupted,
        default,
    )?;
    fs::rename(&f.repo, &offline)?;
    assert_eq!(crate::apply::resume_transaction(&exact_root)?, Some(6));
    for (root, keeps_optional) in [(&staged, true), (&exact_root, false)] {
        assert!(!root.join(legacy).exists());
        assert_eq!(fs::read_to_string(root.join(default))?, "new");
        let installed = list_packages(root, Scope::Installed)?;
        assert!(
            installed
                .iter()
                .all(|row| row.name != "desktop/old-default")
        );
        assert!(
            installed
                .iter()
                .any(|row| row.name == addon && row.status == Status::Explicit)
        );
        assert!(
            installed
                .iter()
                .any(|row| row.name == shared && row.status == Status::Dependency)
        );
        assert_eq!(
            installed
                .iter()
                .find(|row| row.name == optional)
                .map(|row| row.status),
            keeps_optional.then_some(Status::Explicit),
        );
        assert!(verify(root)?.iter().all(|finding| !finding.is_error));
    }
    Ok(())
}

#[test]
fn url_publishers_refresh_and_offer_choices_without_replacing_the_signed_profile() -> Result<()> {
    let main = Fixture::new()?;
    let companion = Fixture::new()?;
    let extras = Fixture::new()?;
    let base = "desktop/base";
    let library = "library/runtime";
    let editor = "apps/editor";
    companion.package_as("seed", library, "1.0.0-0", String::new())?;
    let pin = fs::read_to_string(companion.repo.join("current"))?;
    companion.package_as("seed", library, "2.0.0-0", String::new())?;
    for version in ["1.0.0-0", "2.0.0-0"] {
        main.package(
            base,
            version,
            main.file(COMPOSITOR, version, "0755", "")?
                + &dependency("require", library, "1.0.0-0"),
        )?;
    }
    main.package(editor, "1.0.0-0", String::new())?;
    extras.package_as("extras", base, "9.0.0-0", String::new())?;
    extras.package_as("extras", library, "9.0.0-0", String::new())?;
    extras.package_as(
        "extras",
        editor,
        "2.0.0-0",
        format!("    require {library:?}\n"),
    )?;
    extras.package_as(
        "extras",
        "apps/conflict",
        "1.0.0-0",
        extras.file(COMPOSITOR, "conflicting content", "0755", "")?,
    )?;
    let work = extras.dir.path();
    let anchor = work.join("root.json");
    let tuf_key = work.join("tuf-key.der");
    let cache = work.join("cache");
    let fresh = Timestamp::now().checked_add(jiff::Span::new().hours(24))?;
    sign_root(&anchor, &tuf_key, None)?;
    let served = work.join("mirror");
    let serve_extras = |version| -> Result<()> {
        let mirror = work.join(format!("mirror-{version}"));
        extras.sign_publisher_release(&mirror, version, fresh, &anchor, &tuf_key, "extras")?;
        let next = work.join("next-mirror");
        std::os::unix::fs::symlink(&mirror, &next)?;
        fs::rename(next, &served)?;
        Ok(())
    };
    serve_extras(1)?;
    let url = Url::from_directory_path(&served).unwrap();
    let url = url.as_str().trim_end_matches('/');

    let refresh = |version: &str| -> Result<()> {
        fs::write(
            main.repo.join("publish-policy.kdl"),
            format!(
                r#"schema-version 1 kind="publish-policy"
publisher "canopa" {{
    builder-key "unused.der"
    profile "desktop" architecture="x86_64" {{
        package "desktop/base@{version}"
        publisher "seed" catalog-sha256={:?} {{ repository {:?}; trust-root {:?}; }}
    }}
}}
"#,
                pin.trim(),
                companion.repo,
                companion.trust
            ),
        )?;
        let release = main.dir.path().join("refresh.kdl");
        let current = fs::read_to_string(main.repo.join("current"))?;
        fs::write(
            &release,
            format!(
                "schema-version 1 kind=\"publish-release\"\nrelease \"canopa\" base-sha256={:?} refresh-profiles=#true\n",
                current.trim()
            ),
        )?;
        publish_release(&main.repo, &main.private, &release)?;
        Ok(())
    };
    refresh("1.0.0-0")?;
    let config = main.dir.path().join("image.kdl");
    fs::write(
        &config,
        format!(
            r#"schema-version 1 kind="image-config"
architecture "x86_64"
release-profile "desktop"
publisher "canopa" {{ repository {:?}; trust-root {:?}; }}
publisher "seed" {{ repository {:?}; trust-root {:?}; }}
"#,
            main.repo, main.trust, companion.repo, companion.trust
        ),
    )?;
    create_configured_image(&main.root, &config)?;
    let add = |key: &Path, cache: &Path| {
        crate::add_publisher_from_url(
            &main.root,
            "extras",
            &crate::image::publishers::MirrorSource {
                url,
                tuf_root: &anchor,
                cache,
                auth: None,
            },
            key,
            &Default::default(),
            None,
        )
    };
    assert!(add(&extras.trust, &cache).is_err());
    assert!(!cache.exists());
    apply(&main.root, &plan(&main.root, Request::InstallProfile)?)?;
    let install = |packages| plan(&main.root, Request::Install { packages });
    let previous = install(vec![editor.into()])?;
    assert!(
        add(&extras.trust, &companion.repo)
            .unwrap_err()
            .to_string()
            .contains("overlaps")
    );
    assert!(add(&main.trust, &cache).is_err());
    assert!(!cache.exists());
    assert_eq!(crate::list_publishers(&main.root)?.len(), 2);
    assert_eq!(add(&extras.trust, &cache)?, cache);
    // A local mirror list puts an unreachable mirror first. Every later
    // refresh and payload fetch fails over to the configured URL.
    let missing = Url::from_directory_path(extras.dir.path().join("missing-mirror")).unwrap();
    fs::create_dir_all(main.root.join("etc/cps/mirrors"))?;
    fs::write(
        main.root.join("etc/cps/mirrors/extras.kdl"),
        format!("schema-version 1 kind=\"mirror-list\"\nmirror \"{missing}\"\n"),
    )?;
    let listed = mirror_release::list_publisher_mirrors(&main.root, &["extras".to_owned()])?;
    assert_eq!(
        listed[0]
            .mirrors
            .iter()
            .map(|mirror| (mirror.url.as_str(), mirror.source))
            .collect::<Vec<_>>(),
        [
            (missing.as_str(), mirror_release::MirrorSource::Local),
            (
                format!("{url}/").as_str(),
                mirror_release::MirrorSource::Configured
            ),
        ]
    );
    assert_eq!(
        fs::read_to_string(cache.join(".tuf/endpoints"))?,
        format!("{url}/metadata/ {url}/targets/\n")
    );
    // Ranking follows a mirror's root history: a mirror that serves a release
    // under a rotated root is current, and the one still on the old release
    // is behind, although the client has not synced the new root yet.
    let rotated_anchor = work.join("rotated-root.json");
    let rotated_key = work.join("rotated-key.der");
    sign_root(&rotated_anchor, &rotated_key, Some(&tuf_key))?;
    let rotated = work.join("rotated-mirror");
    extras.sign_publisher_release(&rotated, 2, fresh, &rotated_anchor, &rotated_key, "extras")?;
    let rotated = Url::from_directory_path(&rotated).unwrap();
    let list = main.root.join("etc/cps/mirrors/extras.kdl");
    fs::write(
        &list,
        format!("schema-version 1 kind=\"mirror-list\"\nmirror \"{rotated}\"\n"),
    )?;
    let ranked = mirror_release::rank_publisher_mirrors(&main.root, &["extras".to_owned()])?;
    let statuses = ranked[0]
        .mirrors
        .iter()
        .map(|mirror| {
            (
                mirror.url.as_str(),
                mirror.probe.as_ref().map(|probe| probe.status),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        statuses,
        [
            (
                rotated.as_str(),
                Some(mirror_release::MirrorStatus::Current)
            ),
            (
                format!("{url}/").as_str(),
                Some(mirror_release::MirrorStatus::Behind)
            ),
        ]
    );
    // Restore the unreachable local mirror and its recorded order.
    fs::write(
        &list,
        format!("schema-version 1 kind=\"mirror-list\"\nmirror \"{missing}\"\n"),
    )?;
    mirror_release::rank_publisher_mirrors(&main.root, &["extras".to_owned()])?;
    assert!(
        apply(&main.root, &previous)
            .unwrap_err()
            .to_string()
            .contains("publisher configuration changed")
    );
    assert!(crate::prefer_publisher(&main.root, "seed").is_err());
    assert!(crate::remove_publisher(&main.root, "canopa").is_err());
    assert!(install(vec![format!("cps://extras/{base}")]).is_err());
    assert!(install(vec!["cps://extras/apps/conflict".into()]).is_err());

    let mut requests = [base.to_owned(), editor.to_owned(), editor.to_owned()];
    let mut prompts = 0;
    crate::query::select_install_sources(&main.root, &mut requests, &mut |name, choices| {
        prompts += 1;
        assert_eq!(name, editor);
        assert_eq!(
            choices
                .iter()
                .map(|choice| (choice.publisher.as_str(), choice.version.as_str()))
                .collect::<Vec<_>>(),
            [("canopa", "1.0.0-0"), ("extras", "2.0.0-0")]
        );
        Ok(1)
    })?;
    assert_eq!(prompts, 1);
    assert_eq!(
        requests,
        [base, "cps://extras/apps/editor", "cps://extras/apps/editor"]
    );
    apply(&main.root, &install(requests.into())?)?;
    let locked = crate::capture_image_lock(&main.root)?;
    assert!(crate::remove_publisher(&main.root, "extras").is_err());

    extras.package_as(
        "extras",
        editor,
        "3.0.0-0",
        format!("    require {library:?}\n")
            + &extras.file("usr/share/extras/editor", "third-party payload", "0644", "")?,
    )?;
    serve_extras(2)?;
    let saved_root = cache.join(".tuf/refresh-root.json");
    let original = fs::read(&saved_root)?;
    let old_extra = fs::read(cache.join("current"))?;
    fs::write(&saved_root, b"changed anchor")?;
    let error = mirror_release::refresh_url_publishers(
        &main.root,
        &BTreeSet::from(["extras"]),
        false,
        true,
        &BTreeMap::new(),
    )
    .unwrap_err();
    assert!(format!("{error:#}").contains("different trust root or publisher"));
    assert_eq!(fs::read(cache.join("current"))?, old_extra);
    fs::write(&saved_root, original)?;

    // Even a marked cache cannot make a signed companion refresh independently.
    fs::create_dir(companion.repo.join(".tuf"))?;
    fs::write(companion.repo.join(".tuf/refresh-root.json"), b"invalid")?;
    let primary_before = fs::read(main.repo.join("current"))?;
    let companion_before = fs::read(companion.repo.join("current"))?;
    assert!(
        mirror_release::refresh_url_publishers(
            &main.root,
            &BTreeSet::new(),
            false,
            true,
            &BTreeMap::new()
        )?
        .is_empty()
    );
    assert_ne!(fs::read(cache.join("current"))?, old_extra);
    assert_eq!(fs::read(main.repo.join("current"))?, primary_before);
    assert_eq!(fs::read(companion.repo.join("current"))?, companion_before);
    refresh("2.0.0-0")?;
    let locked_config = work.join("locked-image.kdl");
    fs::write(
        &locked_config,
        format!(
            "{}publisher \"extras\" {{ repository {cache:?}; trust-root {:?}; }}\n",
            fs::read_to_string(&config)?,
            extras.trust,
        ),
    )?;
    let locked_root = work.join("locked-root");
    crate::create_image_from_lock(&locked_root, &locked_config, &locked)?;
    let request = Request::InstallLock {
        lock: Box::new(locked.clone()),
    };
    let saved_lock_plan = plan(&locked_root, request.clone())?;
    assert_eq!(saved_lock_plan.catalogs["seed"], pin.trim());

    let mut altered = serde_json::to_value(&locked)?;
    assert_eq!(altered["format"], 1);
    assert_eq!(altered["kind"], "image-lock");
    let lock_file = work.join("test.lock.json");
    let mut untyped = altered.clone();
    untyped.as_object_mut().unwrap().remove("kind");
    fs::write(&lock_file, serde_json::to_vec(&untyped)?)?;
    let error = crate::read_image_lock(&lock_file).unwrap_err();
    assert!(format!("{error:#}").contains("missing field `kind`"));
    let mut wrong_version = altered.clone();
    wrong_version["format"] = 2.into();
    fs::write(&lock_file, serde_json::to_vec(&wrong_version)?)?;
    let error = crate::read_image_lock(&lock_file).unwrap_err();
    assert!(format!("{error:#}").contains("unsupported image lock format"));
    fs::write(&lock_file, serde_json::to_vec(&altered)?)?;
    assert_eq!(crate::read_image_lock(&lock_file)?, locked);

    altered["packages"][editor]["manifest_sha256"] = serde_json::Value::String("0".repeat(64));
    let bad = Request::InstallLock {
        lock: Box::new(serde_json::from_value(altered)?),
    };
    assert!(
        format!("{:#}", plan(&locked_root, bad).unwrap_err()).contains("exact manifest digest")
    );
    let saved_lock_plan = serde_json::from_slice(&serde_json::to_vec(&saved_lock_plan)?)?;
    fetch_plan(&locked_root, &saved_lock_plan)?;
    apply(&locked_root, &saved_lock_plan)?;
    let diff = crate::image_diff(&main.root, &locked_root, true)?;
    assert_ne!(diff.before.id, diff.after.id);
    assert!(diff.packages.is_empty() && diff.paths.unwrap().is_empty());
    assert_eq!(crate::capture_image_lock(&locked_root)?, locked);
    // Composing the lock again records the same state, byte for byte.
    let repeated_root = work.join("repeated-root");
    crate::create_image_from_lock(&repeated_root, &locked_config, &locked)?;
    let repeated_plan = plan(&repeated_root, request.clone())?;
    assert_eq!(repeated_plan.id()?, saved_lock_plan.id()?);
    apply(&repeated_root, &repeated_plan)?;
    let database = "usr/lib/sysimage/cps/state.sqlite";
    assert!(
        fs::read(locked_root.join(database))? == fs::read(repeated_root.join(database))?,
        "two composes of one lock recorded different state"
    );
    // The configuration can name another identity.
    let id = "a47593c2-e985-42d2-92b6-44c7057e1e96";
    let named_config = work.join("named-image.kdl");
    fs::write(
        &named_config,
        format!("{}image-id {id:?}\n", fs::read_to_string(&locked_config)?),
    )?;
    assert_eq!(
        crate::create_image_from_lock(&work.join("named-root"), &named_config, &locked)?,
        id
    );
    let bundle = work.join("bundle");
    crate::export_image_bundle(&locked_root, &bundle)?;
    assert!(crate::export_image_bundle(&locked_root, &bundle).is_err());
    let repo_offline = main.repo.with_extension("offline");
    fs::rename(&main.repo, &repo_offline)?;
    let bundled_root = work.join("bundled-root");
    let blob = fs::read_dir(bundle.join("repositories/canopa/blobs"))?
        .next()
        .unwrap()?
        .path();
    let saved_blob = blob.with_extension("saved");
    fs::rename(&blob, &saved_blob)?;
    let error =
        crate::create_image_from_bundle(&bundled_root, &locked_config, &bundle).unwrap_err();
    assert!(format!("{error:#}").contains("missing or damaged bundle payloads"));
    assert!(!bundled_root.exists());
    fs::rename(&saved_blob, &blob)?;
    crate::create_image_from_bundle(&bundled_root, &locked_config, &bundle)?;
    let bundle_lock = crate::read_image_lock(&bundle.join("image.lock.json"))?;
    let bundled_plan = plan(
        &bundled_root,
        Request::InstallLock {
            lock: Box::new(bundle_lock),
        },
    )?;
    apply(&bundled_root, &bundled_plan)?;
    assert_eq!(crate::capture_image_lock(&bundled_root)?, locked);
    let diff = crate::image_diff(&locked_root, &bundled_root, true)?;
    assert_eq!(diff.before.id, diff.after.id);
    assert!(diff.packages.is_empty());
    fs::rename(&repo_offline, &main.repo)?;
    assert!(plan(&locked_root, request).is_err());

    // A failed optional mirror can have a newer catalog cached with missing
    // payloads. Plan the base update without selecting any of those packages.
    let offline_mirror = served.with_extension("offline");
    fs::rename(&served, &offline_mirror)?;
    let full_upgrade = plan(&main.root, Request::Update)?;
    let fetch_error = fetch_plan(&main.root, &full_upgrade).unwrap_err();
    let publisher = fetch_error
        .downcast_ref::<crate::apply::PublisherFetchError>()
        .unwrap();
    assert_eq!(publisher.0, "extras");
    let refresh_with = |policies: &BTreeMap<String, mirror_release::RefreshPolicy>| {
        mirror_release::refresh_url_publishers(&main.root, &BTreeSet::new(), false, true, policies)
    };
    // By default an unavailable optional mirror fails the update.
    let error = refresh_with(&BTreeMap::new()).unwrap_err();
    assert!(format!("{error:#}").contains("does not allow deferral"));
    let defer = BTreeMap::from([(
        "extras".to_owned(),
        mirror_release::RefreshPolicy {
            defer_unavailable_hours: Some(24),
        },
    )]);
    let freshness = mirror_release::url_publisher_freshness(&main.root, &defer)?;
    assert_eq!(freshness.len(), 1);
    assert!(!freshness[0].beyond_policy && freshness[0].metadata_expires.is_some());
    let deferred = refresh_with(&defer)?;
    assert_eq!(deferred, BTreeSet::from(["extras".to_owned()]));
    assert_eq!(
        mirror_release::refresh_url_publishers(
            &main.root,
            &BTreeSet::new(),
            true,
            false,
            &BTreeMap::new()
        )?,
        deferred
    );
    // Deferral ends once the cache is older than the policy allows.
    let refreshed = cache.join(".tuf/refreshed");
    let last_refresh = fs::read(&refreshed)?;
    fs::write(&refreshed, b"1000\n")?;
    let error = refresh_with(&defer).unwrap_err();
    assert!(format!("{error:#}").contains("older than the refresh policy allows"));
    assert!(mirror_release::url_publisher_freshness(&main.root, &defer)?[0].beyond_policy);
    fs::write(&refreshed, last_refresh)?;
    // A mirror that fails verification is never deferred.
    let tampered = work.join("tampered-mirror");
    fs::create_dir_all(tampered.join("metadata"))?;
    std::os::unix::fs::symlink(
        fs::canonicalize(&offline_mirror)?.join("targets"),
        tampered.join("targets"),
    )?;
    for entry in fs::read_dir(offline_mirror.join("metadata"))? {
        let entry = entry?;
        fs::copy(
            entry.path(),
            tampered.join("metadata").join(entry.file_name()),
        )?;
    }
    let timestamp = tampered.join("metadata/timestamp.json");
    let mut forged: serde_json::Value = serde_json::from_slice(&fs::read(&timestamp)?)?;
    forged["signed"]["version"] = 999.into();
    fs::write(&timestamp, serde_json::to_vec(&forged)?)?;
    std::os::unix::fs::symlink(&tampered, &served)?;
    let error = refresh_with(&defer).unwrap_err();
    assert!(
        format!("{error:#}").contains("not availability"),
        "{error:#}"
    );
    fs::remove_file(&served)?;
    let (base_only, _) = crate::plan::plan_system(
        &main.root,
        Request::Update,
        crate::PlanOptions::default(),
        crate::plan::UpdateSelection {
            deferred_publishers: Some(&deferred),
            ..Default::default()
        },
    )?;
    assert_eq!(base_only.deferred_publishers(), &deferred);
    assert_eq!(base_only.catalogs["seed"], pin.trim());
    assert!(!base_only.catalogs.contains_key("extras"));
    assert!(
        base_only
            .package_changes()
            .iter()
            .any(|change| change.name == base)
    );
    assert!(
        base_only
            .package_changes()
            .iter()
            .all(|change| change.name != editor)
    );

    // A saved plan must still be applicable when even the optional local
    // cache is unavailable. The installed optional package keeps its archive.
    fs::rename(&cache, cache.with_extension("unavailable"))?;
    let base_only = serde_json::from_slice(&serde_json::to_vec(&base_only)?)?;
    fetch_plan(&main.root, &base_only)?;
    let base_upgrade = work.join("base-only-upgrade");
    crate::boot::stage_directory_copy(&main.root, &base_upgrade, &base_only)?;
    assert!(verify(&base_upgrade)?.is_empty());
    assert!(
        list_packages(&base_upgrade, Scope::Installed)?
            .iter()
            .any(|row| { row.id == "cps://extras/apps/editor@2.0.0-0" })
    );
    assert_eq!(
        fs::read_to_string(base_upgrade.join(COMPOSITOR))?,
        "2.0.0-0"
    );
    fs::rename(cache.with_extension("unavailable"), &cache)?;
    fs::rename(&offline_mirror, &served)?;

    let upgrade = plan(&main.root, Request::Update)?;
    assert_eq!(upgrade.catalogs["seed"], pin.trim());
    let staged = main.dir.path().join("upgrade");
    fetch_plan(&main.root, &upgrade)?;
    crate::boot::stage_directory_copy(&main.root, &staged, &upgrade)?;
    assert_eq!(fs::read_to_string(staged.join(COMPOSITOR))?, "2.0.0-0");
    let installed = list_packages(&staged, Scope::Installed)?;
    assert!(
        installed
            .iter()
            .any(|row| row.id == "cps://extras/apps/editor@3.0.0-0")
    );
    assert!(
        installed
            .iter()
            .any(|row| row.id == "cps://seed/library/runtime@1.0.0-0")
    );
    for repo in [&main.repo, &companion.repo, &cache] {
        fs::rename(repo, repo.with_extension("offline"))?;
    }
    assert!(verify(&staged)?.is_empty());
    Ok(())
}

#[test]
fn release_upgrade_profiles_check_retained_packages_and_path_transitions() -> Result<()> {
    let f = Fixture::new()?;
    f.package("library/legacy", "1.0.0-0", String::new())?;
    f.package(
        "desktop/compositor",
        "1.0.0-0",
        dependency("require", "library/legacy", "1.0.0-0"),
    )?;
    f.package(
        "desktop/session",
        "1.0.0-0",
        dependency("require", "library/legacy", "1.0.0-0"),
    )?;
    f.package(
        "test/layout",
        "1.0.0-0",
        "    dir \"opt/layout\" mode=\"0755\"\n".to_owned(),
    )?;
    let baseline = fs::read_to_string(f.repo.join("current"))?;
    f.package(
        "desktop/compositor",
        "2.0.0-0",
        dependency("exclude", "library/legacy", "1.0.0-0"),
    )?;
    f.package("desktop/session", "2.0.0-0", String::new())?;
    f.package(
        "test/layout",
        "2.0.0-0",
        // Path type transitions are allowed; changed directory metadata is not.
        "    dir \"opt/layout\" mode=\"0700\"\n".to_owned(),
    )?;
    f.package("test/retire", "1.0.0-0", String::new())?;
    let old = fs::read_to_string(f.repo.join("current"))?;
    let id = "cps://canopa/test/retire@1.0.0-0";
    let write_policy = |root: &str| {
        fs::write(
            f.repo.join("publish-policy.kdl"),
            format!(
                "schema-version 1 kind=\"publish-policy\"\npublisher \"canopa\" {{\n    builder-key \"builder.der\"\n    profile \"desktop\" architecture=\"x86_64\" upgrade-from-sha256={:?} {{\n        package {root:?}\n    }}\n}}\n",
                baseline.trim(),
            ),
        )
    };
    write_policy("desktop/compositor")?;
    let error = withdraw_package(&f.repo, &f.private, id).unwrap_err();
    let message = format!("{error:#}");
    assert!(message.contains("update selects cps://canopa/desktop/compositor@1.0.0-0 instead of cps://canopa/desktop/compositor@2.0.0-0"), "{message}");
    assert_eq!(fs::read_to_string(f.repo.join("current"))?, old);

    write_policy("desktop/session")?;
    let error =
        withdraw_package(&f.repo, &f.private, "cps://canopa/library/legacy@1.0.0-0").unwrap_err();
    let message = format!("{error:#}");
    assert!(
        message.contains("update retains unavailable package cps://canopa/library/legacy@1.0.0-0"),
        "{message}"
    );
    assert_eq!(fs::read_to_string(f.repo.join("current"))?, old);

    write_policy("test/layout")?;
    let error = withdraw_package(&f.repo, &f.private, id).unwrap_err();
    let message = format!("{error:#}");
    assert!(
        message.contains("directory or metadata conflict at opt/layout"),
        "{message}"
    );
    assert_eq!(fs::read_to_string(f.repo.join("current"))?, old);
    write_policy("desktop/compositor")?;
    let release = f.dir.path().join("obsolete.kdl");
    fs::write(
        &release,
        format!(
            "schema-version 1 kind=\"publish-release\"\nrelease \"canopa\" base-sha256={:?} {{\n    obsolete \"cps://canopa/library/legacy@2.0.0-0\"\n}}\n",
            old.trim(),
        ),
    )?;
    publish_release(&f.repo, &f.private, &release)?;
    assert_eq!(
        list_obsoletions(&f.repo, "canopa", &f.trust)?,
        ["cps://canopa/library/legacy@2.0.0-0"]
    );
    Ok(())
}

#[test]
fn signed_renames_upgrade_in_one_transaction_and_preserve_install_intent() -> Result<()> {
    use crate::{add_publisher, apply::resume_transaction, prefer_publisher};

    let f = Fixture::new()?;
    let other = Fixture::new()?;
    let old = "apps/old-editor";
    let intermediate = "apps/editor";
    let successor = "apps/text-editor";
    let old_addon = "apps/old-addon";
    let addon = "apps/addon";
    let launcher = "apps/launcher";
    f.package(old, "1.0.0-0", f.file(COMPOSITOR, "old", "0755", "")?)?;
    f.package(old_addon, "1.0.0-0", String::new())?;
    f.package(
        launcher,
        "1.0.0-0",
        dependency("require", old_addon, "1.0.0-0"),
    )?;
    other.package_as("other", successor, "9.0.0-0", String::new())?;
    f.create()?;
    add_publisher(&f.root, "other", &other.repo, &other.trust)?;
    prefer_publisher(&f.root, "other")?;
    let install = |packages: &[&str]| Request::Install {
        packages: packages.iter().map(|name| (*name).into()).collect(),
    };
    apply(&f.root, &plan(&f.root, install(&[old, launcher]))?)?;
    let conflicting = f.dir.path().join("conflicting-publisher");
    crate::boot::stage_directory_copy(
        &f.root,
        &conflicting,
        &plan(&f.root, install(&["cps://other/apps/text-editor"]))?,
    )?;
    f.package(
        intermediate,
        "1.0.0-0",
        f.file(COMPOSITOR, "intermediate", "0755", "")?,
    )?;
    f.package(successor, "1.0.0-0", f.file(COMPOSITOR, "new", "0755", "")?)?;
    f.package(addon, "1.0.0-0", String::new())?;

    let release = f.dir.path().join("rename.kdl");
    let publish_rename = |actions: &str| -> Result<String> {
        let current = fs::read_to_string(f.repo.join("current"))?;
        fs::write(
            &release,
            format!(
                "schema-version 1 kind=\"publish-release\"\nrelease \"canopa\" base-sha256={:?} {{\n{actions}\n}}\n",
                current.trim()
            ),
        )?;
        publish_release(&f.repo, &f.private, &release)
    };
    let current = fs::read_to_string(f.repo.join("current"))?;
    for target in ["cps://other/apps/editor", "apps/missing"] {
        assert!(
            publish_rename(&format!(
                "rename \"cps://canopa/{old}@2.0.0-0\" to={target:?}"
            ))
            .is_err()
        );
        assert_eq!(fs::read_to_string(f.repo.join("current"))?, current);
    }
    publish_rename(&format!(
        "rename \"cps://canopa/{old}@2.0.0-0\" to={intermediate:?}\nrename \"cps://canopa/{old_addon}@2.0.0-0\" to={addon:?}"
    ))?;
    assert!(
        plan(&f.root, Request::Update).is_err(),
        "launcher still requires the old addon"
    );
    assert!(
        format!("{:#}", plan(&f.root, install(&[launcher])).unwrap_err())
            .contains("upgrade the image")
    );
    f.package(launcher, "2.0.0-0", String::new())?;
    let saved = plan(&f.root, Request::Update)?;
    publish_rename(&format!(
        "rename \"cps://canopa/{intermediate}@2.0.0-0\" to={successor:?}"
    ))?;
    let error = plan(&conflicting, Request::Update).unwrap_err();
    assert!(format!("{error:#}").contains("reserved for a different publisher"));
    let staged = f.dir.path().join("pinned-rename");
    crate::boot::stage_directory_copy(&f.root, &staged, &saved)?;
    assert_eq!(fs::read_to_string(staged.join(COMPOSITOR))?, "intermediate");
    assert_eq!(fs::read_to_string(f.root.join(COMPOSITOR))?, "old");
    let current = fs::read_to_string(f.repo.join("current"))?;
    assert!(
        publish_rename(&format!(
            "rename \"cps://canopa/{successor}@2.0.0-0\" to={old:?}"
        ))
        .is_err()
    );
    assert_eq!(fs::read_to_string(f.repo.join("current"))?, current);
    assert!(f.package(old, "3.0.0-0", String::new()).is_err());

    for (freeze, unfreeze, message) in [
        (old.to_owned(), old, "validate the replacement"),
        (
            format!("{successor}@9.0.0-0"),
            successor,
            "resolving package selection with freezes",
        ),
    ] {
        apply(
            &f.root,
            &plan(
                &f.root,
                Request::Freeze {
                    packages: vec![freeze],
                    reason: Some("validate the replacement".into()),
                },
            )?,
        )?;
        let error = plan(&f.root, Request::Update).unwrap_err();
        assert!(format!("{error:#}").contains(message), "{error:#}");
        apply(
            &f.root,
            &plan(
                &f.root,
                Request::Unfreeze {
                    packages: vec![unfreeze.into()],
                },
            )?,
        )?;
    }

    let upgrade = plan(&f.root, Request::Update)?;
    interrupt_apply_at(
        &f.root,
        &f.dir.path().join("rename-plan.json"),
        &upgrade,
        COMPOSITOR,
    )?;
    fs::rename(&f.repo, f.repo.with_extension("offline"))?;
    resume_transaction(&f.root)?;
    assert_eq!(fs::read_to_string(f.root.join(COMPOSITOR))?, "new");
    let installed = list_packages(&f.root, Scope::Installed)?;
    assert_eq!(
        installed
            .iter()
            .map(|row| (row.id.as_str(), row.status))
            .collect::<Vec<_>>(),
        [
            ("cps://canopa/apps/addon@1.0.0-0", Status::Dependency),
            ("cps://canopa/apps/launcher@2.0.0-0", Status::Explicit),
            ("cps://canopa/apps/text-editor@1.0.0-0", Status::Explicit),
        ]
    );
    assert!(verify(&f.root)?.is_empty());
    Ok(())
}

#[test]
fn signed_profile_renames_require_the_successor_and_keep_local_marks_separate() -> Result<()> {
    use crate::query::{ProfileRole, list_package_intent};

    let f = Fixture::new()?;
    let base = "apps/base";
    let next_base = "apps/new-base";
    let local = "apps/local";
    let next_local = "apps/new-local";
    for name in [base, next_base, local, next_local, "apps/unrelated"] {
        f.package(name, "1.0.0-0", String::new())?;
    }
    let policy = |name: &str| -> Result<()> {
        fs::write(
            f.repo.join("publish-policy.kdl"),
            format!(
                "schema-version 1 kind=\"publish-policy\"\npublisher \"canopa\" {{\n    builder-key \"unused.der\"\n    profile \"desktop\" architecture=\"x86_64\" {{ package {name:?}; }}\n}}\n"
            ),
        )?;
        Ok(())
    };
    let release = f.dir.path().join("release.kdl");
    let publish_profile = |actions: &str| -> Result<String> {
        let current = fs::read_to_string(f.repo.join("current"))?;
        fs::write(
            &release,
            format!(
                "schema-version 1 kind=\"publish-release\"\nrelease \"canopa\" base-sha256={:?} refresh-profiles=#true {{\n{actions}\n}}\n",
                current.trim()
            ),
        )?;
        publish_release(&f.repo, &f.private, &release)
    };
    policy(base)?;
    publish_profile("")?;
    let config = f.dir.path().join("image.kdl");
    fs::write(
        &config,
        format!(
            "schema-version 1 kind=\"image-config\"\nrelease-profile \"desktop\"\npublisher \"canopa\" {{ repository {:?}; trust-root {:?}; }}\n",
            f.repo, f.trust
        ),
    )?;
    crate::create_configured_image(&f.root, &config)?;
    apply(&f.root, &plan(&f.root, Request::InstallProfile)?)?;
    apply(
        &f.root,
        &plan(
            &f.root,
            Request::Install {
                packages: vec![local.into()],
            },
        )?,
    )?;
    let actions = format!(
        "rename \"cps://canopa/{base}@2.0.0-0\" to={next_base:?}\nrename \"cps://canopa/{local}@2.0.0-0\" to={next_local:?}"
    );
    let current = fs::read_to_string(f.repo.join("current"))?;
    policy("apps/unrelated")?;
    let error = publish_profile(&actions).unwrap_err();
    assert!(format!("{error:#}").contains("signed profile update must include its successor"));
    assert_eq!(fs::read_to_string(f.repo.join("current"))?, current);
    policy(next_base)?;
    publish_profile(&actions)?;
    let update = plan(&f.root, Request::Update)?;
    assert_eq!(update.request, Request::UpdateProfile);
    apply(&f.root, &update)?;
    let intent = list_package_intent(&f.root)?;
    assert_eq!(
        intent
            .iter()
            .map(|row| (row.id.as_str(), row.requested, row.profile))
            .collect::<Vec<_>>(),
        [
            (
                "cps://canopa/apps/new-base@1.0.0-0",
                false,
                ProfileRole::Root
            ),
            (
                "cps://canopa/apps/new-local@1.0.0-0",
                true,
                ProfileRole::None
            ),
        ]
    );
    assert!(verify(&f.root)?.is_empty());
    Ok(())
}

#[test]
fn upgrade_profile_reuses_signed_baseline_roots_and_companions() -> Result<()> {
    let f = Fixture::new()?;
    let seed = Fixture::new()?;
    let root_dir = "    dir \"opt/pinned-root\" mode=\"0755\"\n".to_string();
    let companion_dir = "    dir \"opt/pinned-companion\" mode=\"0755\"\n".to_string();
    let runtime_requirement = "    require \"library/runtime\"\n";
    seed.package_as("seed", "library/runtime", "1.0.0-0", companion_dir.clone())?;
    let old_pin = fs::read_to_string(seed.repo.join("current"))?;
    f.package(
        "desktop/compositor",
        "1.0.0-0",
        format!("{runtime_requirement}{root_dir}"),
    )?;
    // Path type transitions are allowed; changed directory metadata is not.
    let replacement = "    dir \"opt/pinned-root\" mode=\"0700\"\n".to_string();
    f.package(
        "desktop/compositor",
        "2.0.0-0",
        format!("{runtime_requirement}{replacement}"),
    )?;
    f.package("desktop/addon", "1.0.0-0", String::new())?;
    f.package("desktop/addon", "2.0.0-0", String::new())?;
    f.package(
        "desktop/runtime-plugin",
        "1.0.0-0",
        dependency("require", "library/runtime", "1.0.0-0"),
    )?;
    f.package("test/retire", "1.0.0-0", String::new())?;

    let write_policy = |version: &str, pin: &str, base: &str, override_pin: &str| {
        fs::write(
            f.repo.join("publish-policy.kdl"),
            format!(
                r#"schema-version 1 kind="publish-policy"
publisher "canopa" {{
    builder-key "builder.der"
    profile "desktop" architecture="x86_64" {base} {{
        package "desktop/compositor@{version}"
        publisher "seed" catalog-sha256={:?} {override_pin} {{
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
        )
    };
    let pointer = f.repo.join("current");
    let unsigned_base = fs::read_to_string(&pointer)?;
    write_policy("1.0.0-0", &old_pin, "", "")?;
    withdraw_package(&f.repo, &f.private, "cps://canopa/test/retire@1.0.0-0")?;
    let signed_base = fs::read_to_string(&pointer)?;
    let base = format!("upgrade-from-sha256={:?}", signed_base.trim());
    let refresh = f.dir.path().join("refresh.kdl");
    fs::write(
        &refresh,
        format!(
            "schema-version 1 kind=\"publish-release\"\nrelease \"canopa\" base-sha256={:?} refresh-profiles=#true\n",
            signed_base.trim()
        ),
    )?;
    let rejected = |release: &Path, expected: &str| -> Result<()> {
        let error = publish_release(&f.repo, &f.private, release).unwrap_err();
        assert!(format!("{error:#}").contains(expected), "{error:#}");
        assert_eq!(fs::read_to_string(&pointer)?, signed_base);
        Ok(())
    };
    let policy = f.repo.join("publish-policy.kdl");
    fs::write(
        &policy,
        fs::read_to_string(&policy)?.replace("architecture=\"x86_64\"", "architecture=\"aarch64\""),
    )?;
    rejected(
        &refresh,
        "image configuration differs from the signed baseline",
    )?;
    write_policy("1.0.0-0", &old_pin, "", "")?;
    assert_eq!(
        publish_release(&f.repo, &f.private, &refresh)?,
        signed_base.trim()
    );

    let config = f.dir.path().join("image.kdl");
    fs::write(
        &config,
        format!(
            r#"schema-version 1 kind="image-config"
architecture "x86_64"
release-profile "desktop"
publisher "canopa" {{
    repository {:?}
    trust-root {:?}
}}
publisher "seed" {{
    repository {:?}
    trust-root {:?}
}}
"#,
            f.repo, f.trust, seed.repo, seed.trust,
        ),
    )?;
    create_configured_image(&f.root, &config)?;
    apply(&f.root, &plan(&f.root, Request::InstallProfile)?)?;
    assert!(f.root.join("opt/pinned-root").is_dir());
    assert!(f.root.join("opt/pinned-companion").is_dir());
    let installed = list_packages(&f.root, Scope::Installed)?;
    assert_eq!(installed.len(), 2);
    assert!(installed.iter().any(|row| {
        row.id == "cps://canopa/desktop/compositor@1.0.0-0" && row.status == Status::Explicit
    }));
    assert!(installed.iter().any(|row| {
        row.id == "cps://seed/library/runtime@1.0.0-0" && row.status == Status::Dependency
    }));
    let error = plan(&f.root, Request::InstallProfile).unwrap_err();
    assert!(format!("{error:#}").contains("requires an image with no installed packages"));
    let same_release = plan(&f.root, Request::Update)?;
    assert_eq!(same_release.request, Request::UpdateProfile);
    assert!(!same_release.summary().contains("Update "));
    let newer_root = f.dir.path().join("locally-newer-image");
    create_configured_image(&newer_root, &config)?;
    let manual = plan(
        &newer_root,
        Request::Install {
            packages: vec!["desktop/compositor@2.0.0-0".to_owned()],
        },
    )?;
    apply(&newer_root, &manual)?;
    let error = plan(&newer_root, Request::Update).unwrap_err();
    assert!(
        format!("{error:#}")
            .contains("signed profile would downgrade cps://canopa/desktop/compositor@2.0.0-0"),
        "{error:#}"
    );
    package_manifest(
        &newer_root,
        "cps://canopa/desktop/compositor@2.0.0-0",
        false,
    )?;

    let conflicting_root = f.dir.path().join("conflicting-image");
    create_configured_image(&conflicting_root, &config)?;
    apply(
        &conflicting_root,
        &plan(&conflicting_root, Request::InstallProfile)?,
    )?;
    let plugin = plan(
        &conflicting_root,
        Request::Install {
            packages: vec!["desktop/runtime-plugin".to_owned()],
        },
    )?;
    apply(&conflicting_root, &plugin)?;
    let addon = plan(
        &f.root,
        Request::Install {
            packages: vec!["desktop/addon@1.0.0-0".to_owned()],
        },
    )?;
    apply(&f.root, &addon)?;

    write_policy("2.0.0-0", &old_pin, "", "")?;
    rejected(
        &refresh,
        "directory or metadata conflict at opt/pinned-root",
    )?;
    // The older catalog would select 2.0 in its baseline, so only the
    // mandatory check from the signed profile at 1.0 detects the transition.
    let older = format!("upgrade-from-sha256={:?}", unsigned_base.trim());
    write_policy("2.0.0-0", &old_pin, &older, "")?;
    rejected(
        &refresh,
        "directory or metadata conflict at opt/pinned-root",
    )?;

    // Withdraw the rejected 2.0 layout so the next release can update the companion alone.
    let retire_newer = f.dir.path().join("withdraw-newer.kdl");
    fs::write(
        &retire_newer,
        format!(
            "schema-version 1 kind=\"publish-release\"\nrelease \"canopa\" base-sha256={:?} {{\n    withdraw \"cps://canopa/desktop/compositor@2.0.0-0\"\n}}\n",
            signed_base.trim()
        ),
    )?;
    let replacement = "    dir \"opt/pinned-companion\" mode=\"0700\"\n".to_string();
    seed.package_as("seed", "library/runtime", "2.0.0-0", replacement)?;
    let new_pin = fs::read_to_string(seed.repo.join("current"))?;
    write_policy(
        "1.0.0-0",
        &new_pin,
        &base,
        &format!("upgrade-from-sha256={:?}", new_pin.trim()),
    )?;
    rejected(&retire_newer, "differs from the signed baseline pin")?;
    write_policy("1.0.0-0", &new_pin, "", "")?;
    rejected(
        &retire_newer,
        "directory or metadata conflict at opt/pinned-companion",
    )?;

    seed.package_as("seed", "library/runtime", "3.0.0-0", companion_dir)?;
    let latest_pin = fs::read_to_string(seed.repo.join("current"))?;
    write_policy("1.0.0-0", &latest_pin, "", "")?;
    let next = publish_release(&f.repo, &f.private, &retire_newer)?;
    fs::write(
        &refresh,
        format!(
            "schema-version 1 kind=\"publish-release\"\nrelease \"canopa\" base-sha256={next:?} refresh-profiles=#true\n"
        ),
    )?;
    let matrix = fs::read_to_string(&policy)?.replace(
        "        package \"desktop/compositor@1.0.0-0\"",
        &format!(
            "        upgrade-from {:?}\n        upgrade-from {next:?}\n        package \"desktop/compositor@1.0.0-0\"",
            signed_base.trim(),
        ),
    );
    fs::write(&policy, &matrix)?;
    assert_eq!(publish_release(&f.repo, &f.private, &refresh)?, next);
    fs::write(
        &policy,
        matrix.replace(
            &format!("upgrade-from {next:?}"),
            &format!("upgrade-from {:?}", unsigned_base.trim()),
        ),
    )?;
    let error = publish_release(&f.repo, &f.private, &refresh).unwrap_err();
    assert!(
        format!("{error:#}").contains("baseline catalog has no signed composition"),
        "{error:#}"
    );
    assert_eq!(fs::read_to_string(&pointer)?.trim(), next);

    write_policy("1.0.0-0", &latest_pin, &older, "")?;
    let error = publish_release(&f.repo, &f.private, &refresh).unwrap_err();
    assert!(
        format!("{error:#}").contains(&format!("checking upgrade from {}", unsigned_base.trim())),
        "{error:#}"
    );
    assert_eq!(fs::read_to_string(&pointer)?.trim(), next);
    let error = plan(&conflicting_root, Request::Update).unwrap_err();
    assert!(
        format!("{error:#}").contains("library/runtime"),
        "{error:#}"
    );
    package_manifest(
        &conflicting_root,
        "cps://seed/library/runtime@1.0.0-0",
        false,
    )?;
    let upgrade = plan(&f.root, Request::Update)?;
    assert_eq!(upgrade.request, Request::UpdateProfile);
    assert_eq!(upgrade.catalogs["seed"], latest_pin.trim());
    let staged = f.dir.path().join("staged");
    crate::boot::stage_directory_copy(&f.root, &staged, &upgrade)?;
    assert!(staged.join("opt/pinned-root").is_dir());
    assert!(staged.join("opt/pinned-companion").is_dir());
    package_manifest(&staged, "cps://seed/library/runtime@3.0.0-0", false)?;
    package_manifest(&f.root, "cps://seed/library/runtime@1.0.0-0", false)?;
    assert!(list_packages(&staged, Scope::Installed)?.iter().any(|row| {
        row.id == "cps://canopa/desktop/addon@2.0.0-0" && row.status == Status::Explicit
    }));
    Ok(())
}

#[test]
fn release_profiles_pin_and_authenticate_sticky_companion_publishers() -> Result<()> {
    let f = Fixture::new()?;
    let seed = Fixture::new()?;
    seed.package_as("seed", "library/runtime", "1.0.0-0", String::new())?;
    let seed_baseline = fs::read_to_string(seed.repo.join("current"))?;
    f.package(
        "desktop/compositor",
        "1.0.0-0",
        dependency("require", "library/runtime", "1.0.0-0"),
    )?;
    let baseline = fs::read_to_string(f.repo.join("current"))?;
    seed.package_as("seed", "library/runtime", "2.0.0-0", String::new())?;
    let seed_current = fs::read_to_string(seed.repo.join("current"))?;
    f.package("library/runtime", "2.0.0-0", String::new())?;
    f.package(
        "desktop/compositor",
        "2.0.0-0",
        dependency("require", "library/runtime", "2.0.0-0"),
    )?;
    f.package("test/retire", "1.0.0-0", String::new())?;
    let pointer = f.repo.join("current");
    let old = fs::read_to_string(&pointer)?;
    let id = "cps://canopa/test/retire@1.0.0-0";
    let write_policy = |pin: &str, key: &Path| {
        fs::write(
            f.repo.join("publish-policy.kdl"),
            format!(
                r#"schema-version 1 kind="publish-policy"
publisher "canopa" {{
    builder-key "builder.der"
    profile "desktop" architecture="x86_64" upgrade-from-sha256={:?} {{
        package "desktop/compositor"
        publisher "seed" catalog-sha256={:?} upgrade-from-sha256={:?} {{
            repository {:?}
            trust-root {key:?}
        }}
    }}
}}
"#,
                baseline.trim(),
                pin.trim(),
                seed_baseline.trim(),
                seed.repo,
            ),
        )
    };

    write_policy(&seed_current, &f.trust)?;
    let error = withdraw_package(&f.repo, &f.private, id).unwrap_err();
    assert!(
        format!("{error:#}").contains("pinned trust root belongs to publisher canopa, not seed"),
        "{error:#}"
    );
    assert_eq!(fs::read_to_string(&pointer)?, old);

    write_policy(&seed_baseline, &seed.trust)?;
    let error = withdraw_package(&f.repo, &f.private, id).unwrap_err();
    let message = format!("{error:#}");
    assert!(message.contains("update selects cps://canopa/desktop/compositor@1.0.0-0 instead of cps://canopa/desktop/compositor@2.0.0-0"), "{message}");
    assert_eq!(fs::read_to_string(&pointer)?, old);

    write_policy(&seed_current, &seed.trust)?;
    fs::remove_file(seed.repo.join("current"))?;
    withdraw_package(&f.repo, &f.private, id)?;
    assert!(list_withdrawals(&f.repo, "canopa", &f.trust)?.contains_key(id));
    Ok(())
}

#[test]
fn profiled_image_follows_signed_catalog_set_and_recovers_saved_plans() -> Result<()> {
    let f = Fixture::new()?;
    let seed = Fixture::new()?;
    let payload = "usr/lib/runtime.marker";
    seed.package_as(
        "seed",
        "library/runtime",
        "1.0.0-0",
        seed.file(payload, "old", "0644", "")?,
    )?;
    let old_pin = fs::read_to_string(seed.repo.join("current"))?;
    seed.package_as(
        "seed",
        "library/runtime",
        "2.0.0-0",
        seed.file(payload, "new", "0644", "")?,
    )?;
    let new_pin = fs::read_to_string(seed.repo.join("current"))?;
    // Create a same-sequence fork and extend it without the real second release.
    fs::write(seed.repo.join("current"), &old_pin)?;
    seed.package_as("seed", "library/fork", "1.0.0-0", String::new())?;
    let equal_fork = fs::read_to_string(seed.repo.join("current"))?;
    seed.package_as("seed", "library/fork", "2.0.0-0", String::new())?;
    let newer_fork = fs::read_to_string(seed.repo.join("current"))?;
    fs::write(seed.repo.join("current"), &new_pin)?;
    f.package(
        "desktop/compositor",
        "1.0.0-0",
        "    require \"library/runtime\"\n".to_owned(),
    )?;
    let pointer = f.repo.join("current");
    let base = fs::read_to_string(&pointer)?;
    let refresh = |base: &str| -> Result<String> {
        let path = f.dir.path().join("refresh.kdl");
        fs::write(
            &path,
            format!(
                "schema-version 1 kind=\"publish-release\"\nrelease \"canopa\" base-sha256={:?} refresh-profiles=#true\n",
                base.trim()
            ),
        )?;
        publish_release(&f.repo, &f.private, &path)
    };
    let error = refresh(&base).unwrap_err();
    assert!(
        format!("{error:#}").contains("refresh-profiles requires release composition profiles")
    );
    assert_eq!(fs::read_to_string(&pointer)?, base);
    let config = f.dir.path().join("image.kdl");
    let write_config = |arch: &str| {
        fs::write(
            &config,
            format!(
                r#"schema-version 1 kind="image-config"
architecture {arch:?}
release-profile "desktop"
publisher "canopa" {{
    repository {:?}
    trust-root {:?}
}}
publisher "seed" {{
    repository {:?}
    trust-root {:?}
}}
"#,
                f.repo, f.trust, seed.repo, seed.trust
            ),
        )
    };
    let write_policy = |pin: &str| {
        fs::write(
            f.repo.join("publish-policy.kdl"),
            format!(
                r#"schema-version 1 kind="publish-policy"
publisher "canopa" {{
    builder-key "builder.der"
    profile "desktop" architecture="x86_64" {{
        package "desktop/compositor"
        publisher "seed" catalog-sha256={:?} {{
            repository {:?}
            trust-root {:?}
        }}
    }}
}}
"#,
                pin.trim(),
                seed.repo,
                seed.trust
            ),
        )
    };
    write_policy(&old_pin)?;
    let first = refresh(&base)?;
    assert_eq!(refresh(&first)?, first);
    write_config("aarch64")?;
    let error = create_configured_image(&f.root, &config).unwrap_err();
    assert!(format!("{error:#}").contains("architecture or facets differ"));
    assert!(!f.root.exists());
    write_config("x86_64")?;
    create_configured_image(&f.root, &config)?;
    let error = crate::prefer_publisher(&f.root, "seed").unwrap_err();
    assert!(format!("{error:#}").contains("fixes this image's publishers"));
    let available = list_packages(&f.root, Scope::Available)?;
    assert!(
        available
            .iter()
            .any(|entry| entry.id == "cps://seed/library/runtime@1.0.0-0")
    );
    assert!(package_manifest(&f.root, "cps://seed/library/runtime@2.0.0-0", true).is_err());
    let saved = plan(&f.root, Request::InstallProfile)?;
    assert_eq!(saved.catalogs["seed"], old_pin.trim());
    let mut altered = saved.clone();
    altered
        .catalogs
        .insert("seed".to_owned(), new_pin.trim().to_owned());
    let error = apply(&f.root, &altered).unwrap_err();
    assert!(format!("{error:#}").contains("differs from the signed release profile"));
    assert!(!f.root.join(payload).exists());

    write_policy(&digest(b"missing companion"))?;
    let error = refresh(&first).unwrap_err();
    assert!(format!("{error:#}").contains("reading companion catalog"));
    assert_eq!(fs::read_to_string(&pointer)?.trim(), first);
    write_policy(&new_pin)?;
    let error = refresh(&base).unwrap_err();
    assert!(format!("{error:#}").contains("release base is stale"));
    let second = refresh(&first)?;
    assert_ne!(first, second);
    for (pin, expected) in [
        (&old_pin, "publisher catalog rollback or fork"),
        (&equal_fork, "publisher catalog rollback or fork"),
        (
            &newer_fork,
            "release drops or changes the published manifest",
        ),
    ] {
        write_policy(pin)?;
        let error = refresh(&second).unwrap_err();
        assert!(format!("{error:#}").contains(expected), "{error:#}");
        assert_eq!(fs::read_to_string(&pointer)?.trim(), second);
    }
    let rotated = Fixture::new()?;
    let rotated_pin =
        rotate_catalog_key(&seed.repo, "seed", new_pin.trim(), &seed.private, &rotated)?;
    write_policy(&rotated_pin)?;
    let third = refresh(&second)?;
    assert_ne!(second, third);
    fs::remove_file(seed.repo.join("current"))?;
    apply(&f.root, &saved)?;
    assert_eq!(fs::read_to_string(f.root.join(payload))?, "old");
    let upgrade = plan(&f.root, Request::Update)?;
    assert_eq!(upgrade.catalogs["seed"], rotated_pin);
    let staged = f.dir.path().join("staged");
    crate::boot::stage_directory_copy(&f.root, &staged, &upgrade)?;
    assert_eq!(fs::read_to_string(staged.join(payload))?, "new");
    assert_eq!(fs::read_to_string(f.root.join(payload))?, "old");
    Ok(())
}

#[test]
fn vex_advisories_gate_only_on_fixed_entries_and_export_csaf() -> Result<()> {
    let f = Fixture::new()?;
    let publish_profile = |policy: &str| -> Result<String> {
        fs::write(f.repo.join("publish-policy.kdl"), policy)?;
        let base = fs::read_to_string(f.repo.join("current"))?;
        let release = f.dir.path().join("refresh.kdl");
        fs::write(
            &release,
            format!(
                "schema-version 1 kind=\"publish-release\"\nrelease \"canopa\" base-sha256={:?} refresh-profiles=#true\n",
                base.trim()
            ),
        )?;
        publish_release(&f.repo, &f.private, &release)
    };

    f.package("library/runtime", "1.0.0-0", String::new())?;
    f.package("library/runtime", "2.0.0-0", String::new())?;
    f.package("library/unchanged", "1.0.0-0", String::new())?;
    let first = publish_profile(
        r#"schema-version 1 kind="publish-policy"
publisher "canopa" {
    builder-key "unused.der"
    profile "server" architecture="x86_64" {
        package "library/runtime@1.0.0-0"
        package "library/unchanged@1.0.0-0"
        advisory "CPS-2026-VEX-1" package="library/runtime" status="not_affected" \
            cve="CVE-2026-99999" justification="vulnerable_code_not_present" \
            published="2026-12-15T00:00:00Z" \
            summary="Optional feature disabled in Canopa build"
        advisory "CPS-2026-VEX-2" package="library/unchanged" status="under_investigation" \
            cve="CVE-2026-88888" severity="medium" \
            summary="Evaluating upstream disclosure"
    }
}
"#,
    )?;
    let config = f.dir.path().join("image.kdl");
    fs::write(
        &config,
        format!(
            r#"schema-version 1 kind="image-config"
architecture "x86_64"
release-profile "server"
publisher "canopa" {{ repository {:?}; trust-root {:?}; }}
"#,
            f.repo, f.trust
        ),
    )?;
    create_configured_image(&f.root, &config)?;
    apply(&f.root, &plan(&f.root, Request::InstallProfile)?)?;

    // Neither not_affected nor under_investigation triggers matching_advisories.
    assert!(crate::plan::matching_advisories(&f.root)?.is_empty());

    // Bump library/runtime to 2.0.0-0 with a fixed advisory; leave library/unchanged as-is.
    let second = publish_profile(&format!(
        r#"schema-version 1 kind="publish-policy"
publisher "canopa" {{
    builder-key "unused.der"
    profile "server" architecture="x86_64" upgrade-from-sha256="{first}" {{
        package "library/runtime@2.0.0-0"
        package "library/unchanged@1.0.0-0"
        advisory "CPS-2026-FIX-1" package="library/runtime" affected="<2.0.0-0" \
            cve="CVE-2026-12345,GHSA-1111-2222-3333" severity="high" \
            cvss="CVSS:3.1/AV:N/AC:L/PR:N/UI:N/S:U/C:H/I:H/A:H" \
            published="2026-12-16T00:00:00Z" \
            summary="Memory safety fix" action="Restart server daemons"
    }}
    profile "desktop" architecture="x86_64" {{
        package "library/runtime@2.0.0-0"
        package "library/unchanged@1.0.0-0"
        advisory "CPS-2026-FIX-1" package="library/runtime" affected="<2.0.0-0" \
            cve="CVE-2026-12345,GHSA-1111-2222-3333" severity="high" \
            cvss="CVSS:3.1/AV:N/AC:L/PR:N/UI:N/S:U/C:H/I:H/A:H" \
            published="2026-12-16T00:00:00Z" \
            summary="Memory safety fix" action="Restart server daemons"
    }}
}}
"#
    ))?;

    let matching = crate::plan::matching_advisories(&f.root)?;
    assert_eq!(matching.len(), 1);
    assert_eq!(matching[0].id, "CPS-2026-FIX-1");
    assert_eq!(
        matching[0].cves,
        vec!["CVE-2026-12345", "GHSA-1111-2222-3333"]
    );
    assert_eq!(matching[0].fixed.as_ref().unwrap().to_string(), "2.0.0-0");

    let export = |profile: &str, generated_at: &str| -> Result<Vec<u8>> {
        let document = crate::export_profile_csaf(
            &f.repo,
            "canopa",
            &f.trust,
            profile,
            Some(&second),
            &[],
            generated_at,
        )?;
        let mut bytes = serde_json::to_vec_pretty(&document)?;
        bytes.push(b'\n');
        Ok(bytes)
    };
    let exported = export("server", "2026-12-20T00:00:00Z")?;
    let csaf: serde_json::Value = serde_json::from_slice(&exported)?;
    assert_eq!(csaf["document"]["csaf_version"], "2.0");
    assert_eq!(csaf["document"]["category"], "csaf_vex");
    let vulns = csaf["vulnerabilities"].as_array().unwrap();
    // CPS-2026-VEX-1 on library/runtime was dropped when library/runtime changed to 2.0.0-0;
    // CPS-2026-VEX-2 on library/unchanged carried forward; CPS-2026-FIX-1 was added.
    assert_eq!(vulns.len(), 2);
    assert!(vulns.iter().any(|v| {
        v["cve"] == "CVE-2026-12345"
            && v["product_status"]["fixed"].is_array()
            && v["scores"][0]["cvss_v3"]["baseScore"] == 9.8
    }));
    assert!(!vulns.iter().any(|v| v["cve"] == "CVE-2026-99999"));
    assert!(vulns.iter().any(|v| {
        v["cve"] == "CVE-2026-88888" && v["product_status"]["under_investigation"].is_array()
    }));

    // An offline recipient regenerates the export from the signed catalog it
    // names, dated by its own tracking date, and compares bytes.
    let date = csaf["document"]["tracking"]["current_release_date"]
        .as_str()
        .unwrap();
    assert_eq!(export("server", date)?, exported);
    // The same advisories under another profile do not match.
    assert_ne!(export("desktop", date)?, exported);
    Ok(())
}

#[test]
fn profile_sbom_and_csaf_require_and_resolve_companion_catalogs() -> Result<()> {
    let f = Fixture::new()?;
    let companion = Fixture::new()?;
    companion.file("usr/lib/libssl.so", "ssl", "0644", "")?;
    let comp_manifest = crate::generate_manifest_for_architecture(
        &companion.proto,
        "seed",
        "library/openssl",
        "3.4.0-1",
        "root",
        "root",
        Some("x86_64"),
    )?;
    fs::write(&companion.recipe, comp_manifest)?;
    companion.trust_publisher("seed")?;
    publish(
        &companion.repo,
        &companion.proto,
        &companion.recipe,
        &companion.private,
    )?;
    let companion_pin = fs::read_to_string(companion.repo.join("current"))?;
    f.package(
        "apps/server",
        "1.0.0-1",
        "    require \"library/openssl\"\n".into(),
    )?;
    fs::write(
        f.repo.join("publish-policy.kdl"),
        format!(
            r#"schema-version 1 kind="publish-policy"
publisher "canopa" {{
    builder-key "unused.der"
    profile "server" architecture="x86_64" {{
        publisher "seed" catalog-sha256={:?} {{
            repository {:?}
            trust-root {:?}
        }}
        package "apps/server"
        advisory "CPS-2026-COMP-1" package="library/openssl" status="not_affected" \
            cve="CVE-2026-77777" justification="vulnerable_code_not_present" \
            summary="Companion package unaffected in this build"
    }}
}}
"#,
            companion_pin.trim(),
            companion.repo,
            companion.trust,
        ),
    )?;
    let base = fs::read_to_string(f.repo.join("current"))?;
    let release = f.dir.path().join("refresh.kdl");
    fs::write(
        &release,
        format!(
            "schema-version 1 kind=\"publish-release\"\nrelease \"canopa\" base-sha256={:?} refresh-profiles=#true\n",
            base.trim()
        ),
    )?;
    let catalog_hash = publish_release(&f.repo, &f.private, &release)?;

    // Without --companion, SBOM and CSAF must fail instead of silently omitting companion packages.
    let sbom_err = crate::export_repo_sbom(
        &f.repo,
        "canopa",
        &f.trust,
        Some("server"),
        Some(&catalog_hash),
        &[],
        crate::SbomFormat::CycloneDx,
        false,
    )
    .unwrap_err();
    assert!(format!("{sbom_err:#}").contains("--companion"));
    let csaf_err = crate::export_profile_csaf(
        &f.repo,
        "canopa",
        &f.trust,
        "server",
        Some(&catalog_hash),
        &[],
        "2026-12-20T00:00:00Z",
    )
    .unwrap_err();
    assert!(format!("{csaf_err:#}").contains("--companion"));

    // With --companion, both resolve the companion package with exact version and digest.
    let companions = [crate::CompanionRepo {
        repo: companion.repo.clone(),
        trust_root: companion.trust.clone(),
    }];
    let sbom = crate::export_repo_sbom(
        &f.repo,
        "canopa",
        &f.trust,
        Some("server"),
        Some(&catalog_hash),
        &companions,
        crate::SbomFormat::CycloneDx,
        false,
    )?;
    let names: Vec<&str> = sbom["components"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["apps/server", "library/openssl"]);

    let csaf = crate::export_profile_csaf(
        &f.repo,
        "canopa",
        &f.trust,
        "server",
        Some(&catalog_hash),
        &companions,
        "2026-12-20T00:00:00Z",
    )?;
    let products = csaf["product_tree"]["full_product_names"]
        .as_array()
        .unwrap();
    assert!(products.iter().any(|p| {
        p["product_id"] == "cps:seed:library/openssl@3.4.0-1"
            && p["product_identification_helper"]["hashes"].is_array()
    }));
    Ok(())
}
