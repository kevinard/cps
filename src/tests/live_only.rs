use std::collections::BTreeSet;

use super::*;
use crate::{
    PlanOptions, create_configured_image,
    plan::{UpdateDiagnostics, UpdateSelection, inspect_update},
    publish_release,
};

fn publish_reboot_package(f: &Fixture, name: &str, version: &str, actions: String) -> Result<()> {
    let manifest = format!(
        "schema-version 1 kind=\"package-manifest\"\npackage {name:?} publisher=\"canopa\" version={version:?} requires-reboot=#true {{\n{actions}}}\n"
    );
    fs::write(&f.recipe, manifest)?;
    publish(&f.repo, &f.proto, &f.recipe, &f.private)?;
    Ok(())
}

#[test]
fn live_only_holds_back_reboot_and_transitive_dependents_while_upgrading_live_packages()
-> Result<()> {
    let f = Fixture::new()?;
    f.package(
        "apps/tool",
        "1.0.0-0",
        f.file("usr/bin/tool", "tool 1", "0755", "")?,
    )?;
    f.package(
        "core/kernel",
        "1.0.0-0",
        f.file("usr/share/kernel/ver", "k1", "0644", "")?,
    )?;
    f.package(
        "apps/app",
        "1.0.0-0",
        "    require \"core/kernel\" version=\">=1.0.0-0\"\n".to_owned()
            + &f.file("usr/bin/app", "app 1", "0755", "")?,
    )?;
    f.package(
        "apps/staged",
        "1.0.0-0",
        f.file("usr/bin/staged", "staged 1", "0755", "")?,
    )?;
    f.create()?;
    apply(
        &f.root,
        &plan(
            &f.root,
            Request::Install {
                packages: vec!["apps/tool".into(), "apps/app".into(), "apps/staged".into()],
            },
        )?,
    )?;

    // Publish a mix of live-safe, requires-reboot, transitively dependent, and
    // stage-package configured updates.
    f.package(
        "apps/tool",
        "2.0.0-0",
        f.file("usr/bin/tool", "tool 2", "0755", "")?,
    )?;
    publish_reboot_package(
        &f,
        "core/kernel",
        "2.0.0-0",
        f.file("usr/share/kernel/ver", "k2", "0644", "")?,
    )?;
    f.package(
        "apps/app",
        "2.0.0-0",
        "    require \"core/kernel\" version=\">=2.0.0-0\"\n".to_owned()
            + &f.file("usr/bin/app", "app 2", "0755", "")?,
    )?;
    f.package(
        "apps/staged",
        "2.0.0-0",
        f.file("usr/bin/staged", "staged 2", "0755", "")?,
    )?;

    let stage_packages = BTreeSet::from(["apps/staged".to_owned()]);
    let mut held_back = Vec::new();
    let live_plan = inspect_update(
        &f.root,
        UpdateDiagnostics {
            held_back: &mut held_back,
            explain: None,
            advisories: None,
        },
        UpdateSelection {
            live_only: true,
            stage_packages: Some(&stage_packages),
            ..UpdateSelection::default()
        },
    )?;

    assert!(live_plan.boot_reason(&stage_packages).is_none());
    let changed: Vec<_> = live_plan
        .package_changes()
        .iter()
        .map(|change| (change.name.as_str(), change.to.as_deref()))
        .collect();
    assert_eq!(changed, vec![("apps/tool", Some("2.0.0-0"))]);

    let held_names: BTreeSet<_> = held_back.iter().map(|u| u.name.as_str()).collect();
    assert_eq!(
        held_names,
        BTreeSet::from(["core/kernel", "apps/app", "apps/staged"])
    );
    assert!(
        held_back.iter().all(|u| u.live_only),
        "all held-back items should be attributed to --live-only: {held_back:?}"
    );

    // Saved plan serialization + replay verification via apply must succeed.
    let saved = serde_json::to_string(&live_plan)?;
    let replayed: Plan = serde_json::from_str(&saved)?;
    apply(&f.root, &replayed)?;
    assert_eq!(fs::read_to_string(f.root.join("usr/bin/tool"))?, "tool 2");
    assert_eq!(fs::read_to_string(f.root.join("usr/bin/app"))?, "app 1");
    assert_eq!(
        fs::read_to_string(f.root.join("usr/bin/staged"))?,
        "staged 1"
    );

    // A second live-only check has nothing left to apply live, while a full
    // upgrade picks up all remaining staged updates.
    let mut after_held = Vec::new();
    let noop = inspect_update(
        &f.root,
        UpdateDiagnostics {
            held_back: &mut after_held,
            explain: None,
            advisories: None,
        },
        UpdateSelection {
            live_only: true,
            stage_packages: Some(&stage_packages),
            ..UpdateSelection::default()
        },
    )?;
    assert!(!noop.changes_image());
    assert_eq!(after_held.len(), 3);
    assert!(after_held.iter().all(|u| u.live_only));

    let full = plan(&f.root, Request::Update)?;
    assert!(full.boot_reason(&stage_packages).is_some());
    assert_eq!(full.package_changes().len(), 3);
    Ok(())
}

#[test]
fn live_only_falls_back_to_earlier_live_version_and_blocks_boot_paths_and_triggers() -> Result<()> {
    if !super::triggers::sandbox_available() {
        return Ok(());
    }
    let f = Fixture::new()?;
    f.package(
        "test/runtime",
        "1.0.0-0",
        super::triggers::runtime(&f, &["/usr/bin/bash"])?,
    )?;
    f.package(
        "apps/gradual",
        "1.0.0-0",
        f.file("usr/bin/gradual", "v1", "0755", "")?,
    )?;
    f.package(
        "system/init",
        "1.0.0-0",
        f.file("usr/lib/systemd/systemd", "init 1", "0755", "")?,
    )?;
    f.package(
        "system/initrd",
        "1.0.0-0",
        dependency("require", "test/runtime", "1.0.0-0")
            + "    dir \"boot\" mode=\"0755\"\n"
            + &f.file(
                "usr/bin/mkinitrd",
                "#!/usr/bin/bash\n: > /boot/initrd.img\n",
                "0755",
                "",
            )?
            + "    trigger \"initrd\" {\n"
            + "        run \"usr/bin/mkinitrd\"\n"
            + "        watch \"etc/initrd.d/*\"\n"
            + "        output \"boot/initrd.img\"\n"
            + "    }\n",
    )?;
    f.package(
        "apps/initrd-cfg",
        "1.0.0-0",
        f.file("etc/initrd.d/local.conf", "cfg 1", "0644", "")?,
    )?;
    f.package(
        "apps/other",
        "1.0.0-0",
        f.file("usr/bin/other", "other 1", "0755", "")?,
    )?;
    f.create()?;
    apply(
        &f.root,
        &plan(
            &f.root,
            Request::Install {
                packages: vec![
                    "apps/gradual".into(),
                    "system/init".into(),
                    "system/initrd".into(),
                    "apps/initrd-cfg".into(),
                    "apps/other".into(),
                ],
            },
        )?,
    )?;

    // 1.5.0-0 is live-safe, 2.0.0-0 requires reboot -> --live-only selects 1.5.0-0.
    f.package(
        "apps/gradual",
        "1.5.0-0",
        f.file("usr/bin/gradual", "v1.5", "0755", "")?,
    )?;
    publish_reboot_package(
        &f,
        "apps/gradual",
        "2.0.0-0",
        f.file("usr/bin/gradual", "v2", "0755", "")?,
    )?;
    // Touches a boot-sensitive path directly.
    f.package(
        "system/init",
        "2.0.0-0",
        f.file("usr/lib/systemd/systemd", "init 2", "0755", "")?,
    )?;
    // Touches a non-boot path watched by a boot-output trigger.
    f.package(
        "apps/initrd-cfg",
        "2.0.0-0",
        f.file("etc/initrd.d/local.conf", "cfg 2", "0644", "")?,
    )?;
    // Ordinary live-safe update.
    f.package(
        "apps/other",
        "2.0.0-0",
        f.file("usr/bin/other", "other 2", "0755", "")?,
    )?;

    let empty = BTreeSet::new();
    let mut held_back = Vec::new();
    let live_plan = inspect_update(
        &f.root,
        UpdateDiagnostics {
            held_back: &mut held_back,
            explain: None,
            advisories: None,
        },
        UpdateSelection {
            live_only: true,
            stage_packages: Some(&empty),
            ..UpdateSelection::default()
        },
    )?;

    assert!(live_plan.boot_reason(&empty).is_none());
    let changed: BTreeMap<_, _> = live_plan
        .package_changes()
        .iter()
        .map(|change| (change.name.as_str(), change.to.as_deref()))
        .collect();
    assert_eq!(
        changed,
        BTreeMap::from([
            ("apps/gradual", Some("1.5.0-0")),
            ("apps/other", Some("2.0.0-0")),
        ])
    );
    let held_names: BTreeSet<_> = held_back.iter().map(|u| u.name.as_str()).collect();
    assert_eq!(
        held_names,
        BTreeSet::from(["apps/gradual", "system/init", "apps/initrd-cfg"])
    );
    assert!(held_back.iter().all(|u| u.live_only));

    apply(&f.root, &live_plan)?;
    assert_eq!(fs::read_to_string(f.root.join("usr/bin/gradual"))?, "v1.5");
    assert_eq!(fs::read_to_string(f.root.join("usr/bin/other"))?, "other 2");
    assert_eq!(
        fs::read_to_string(f.root.join("usr/lib/systemd/systemd"))?,
        "init 1"
    );
    assert_eq!(
        fs::read_to_string(f.root.join("etc/initrd.d/local.conf"))?,
        "cfg 1"
    );
    Ok(())
}

#[test]
fn live_only_respects_signed_release_profiles() -> Result<()> {
    let f = Fixture::new()?;
    let extras = Fixture::new()?;
    extras.trust_publisher("extras")?;

    f.package(
        "base/core",
        "1.0.0-0",
        f.file("usr/share/base/core", "core 1", "0644", "")?,
    )?;
    publish_reboot_package(
        &f,
        "base/core",
        "2.0.0-0",
        f.file("usr/share/base/core", "core 2", "0644", "")?,
    )?;
    for (ver, content) in [
        ("1.0.0-0", "base-app 1"),
        ("2.0.0-0", "base-app 2"),
        ("3.0.0-0", "base-app 3"),
    ] {
        f.package(
            "base/app",
            ver,
            f.file("usr/bin/base-app", content, "0755", "")?,
        )?;
    }
    extras.package_as(
        "extras",
        "apps/local",
        "1.0.0-0",
        extras.file("usr/bin/local", "local 1", "0755", "")?,
    )?;

    let publish_profile = |core_ver: &str, app_ver: &str| -> Result<()> {
        fs::write(
            f.repo.join("publish-policy.kdl"),
            format!(
                r#"schema-version 1 kind="publish-policy"
publisher "canopa" {{
    builder-key "builder.der"
    profile "desktop" architecture="x86_64" {{
        package "base/core@{core_ver}"
        package "base/app@{app_ver}"
    }}
}}
"#,
            ),
        )?;
        let base = fs::read_to_string(f.repo.join("current"))?;
        let release = f.dir.path().join("release.kdl");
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
    publish_profile("1.0.0-0", "1.0.0-0")?;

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
    crate::image::publishers::add_publisher(&f.root, "extras", &extras.repo, &extras.trust)?;
    apply(
        &f.root,
        &plan(
            &f.root,
            Request::Install {
                packages: vec!["apps/local".into()],
            },
        )?,
    )?;

    // Release 2: live-safe profile update + live-safe local update -> both apply live.
    publish_profile("1.0.0-0", "2.0.0-0")?;
    extras.package_as(
        "extras",
        "apps/local",
        "2.0.0-0",
        extras.file("usr/bin/local", "local 2", "0755", "")?,
    )?;

    let empty = BTreeSet::new();
    let mut held_back = Vec::new();
    let rel2 = inspect_update(
        &f.root,
        UpdateDiagnostics {
            held_back: &mut held_back,
            explain: None,
            advisories: None,
        },
        UpdateSelection {
            live_only: true,
            stage_packages: Some(&empty),
            ..UpdateSelection::default()
        },
    )?;
    assert_eq!(rel2.request, Request::UpdateProfile);
    assert!(rel2.boot_reason(&empty).is_none());
    assert!(held_back.is_empty());
    apply(&f.root, &rel2)?;
    assert_eq!(
        fs::read_to_string(f.root.join("usr/bin/base-app"))?,
        "base-app 2"
    );
    assert_eq!(fs::read_to_string(f.root.join("usr/bin/local"))?, "local 2");

    // Release 3: profile updates a requires-reboot package AND a live base package,
    // while extras updates apps/local -> profile stays pinned atomically at Release 2,
    // and apps/local still upgrades live!
    publish_profile("2.0.0-0", "3.0.0-0")?;
    extras.package_as(
        "extras",
        "apps/local",
        "3.0.0-0",
        extras.file("usr/bin/local", "local 3", "0755", "")?,
    )?;

    let rel3_live = inspect_update(
        &f.root,
        UpdateDiagnostics {
            held_back: &mut held_back,
            explain: None,
            advisories: None,
        },
        UpdateSelection {
            live_only: true,
            stage_packages: Some(&empty),
            ..UpdateSelection::default()
        },
    )?;
    assert_eq!(rel3_live.request, Request::Update);
    assert!(rel3_live.boot_reason(&empty).is_none());
    let changed: Vec<_> = rel3_live
        .package_changes()
        .iter()
        .map(|change| (change.name.as_str(), change.to.as_deref()))
        .collect();
    assert_eq!(changed, vec![("apps/local", Some("3.0.0-0"))]);
    let held_names: BTreeSet<_> = held_back.iter().map(|u| u.name.as_str()).collect();
    assert_eq!(held_names, BTreeSet::from(["base/core", "base/app"]));
    assert!(held_back.iter().all(|u| u.live_only));

    // Replay & apply saved live-only plan, then verify full upgrade moves to Release 3.
    let saved = serde_json::to_string(&rel3_live)?;
    let replayed: Plan = serde_json::from_str(&saved)?;
    apply(&f.root, &replayed)?;
    assert_eq!(fs::read_to_string(f.root.join("usr/bin/local"))?, "local 3");
    assert_eq!(
        fs::read_to_string(f.root.join("usr/bin/base-app"))?,
        "base-app 2"
    );

    let full = plan(&f.root, Request::Update)?;
    assert_eq!(full.request, Request::UpdateProfile);
    assert!(full.boot_reason(&empty).is_some());
    apply(&f.root, &full)?;
    assert_eq!(
        fs::read_to_string(f.root.join("usr/bin/base-app"))?,
        "base-app 3"
    );
    assert_eq!(
        fs::read_to_string(f.root.join("usr/share/base/core"))?,
        "core 2"
    );
    Ok(())
}

#[test]
fn exclude_patterns_hold_back_matching_packages_dependents_and_autoremove() -> Result<()> {
    let f = Fixture::new()?;
    f.package(
        "database/postgres",
        "1.0.0-0",
        f.file("usr/bin/postgres", "pg 1", "0755", "")?,
    )?;
    f.package(
        "database/client",
        "1.0.0-0",
        f.file("usr/bin/psql", "psql 1", "0755", "")?,
    )?;
    f.package(
        "apps/unused-dep",
        "1.0.0-0",
        f.file("usr/bin/unused-dep", "dep 1", "0755", "")?,
    )?;
    f.package(
        "apps/app",
        "1.0.0-0",
        "    require \"database/postgres\" version=\">=1.0.0-0\"\n    require \"database/client\"\n    require \"apps/unused-dep\"\n"
            .to_owned()
            + &f.file("usr/bin/app", "app 1", "0755", "")?,
    )?;
    f.package(
        "apps/tool",
        "1.0.0-0",
        f.file("usr/bin/tool", "tool 1", "0755", "")?,
    )?;
    f.create()?;
    apply(
        &f.root,
        &plan(
            &f.root,
            Request::Install {
                packages: vec![
                    "database/postgres".into(),
                    "apps/app".into(),
                    "apps/tool".into(),
                ],
            },
        )?,
    )?;

    // Publish v2 for everything; apps/app v2 requires database/postgres >= 2.0.0-0.
    f.package(
        "database/postgres",
        "2.0.0-0",
        f.file("usr/bin/postgres", "pg 2", "0755", "")?,
    )?;
    f.package(
        "database/client",
        "2.0.0-0",
        f.file("usr/bin/psql", "psql 2", "0755", "")?,
    )?;
    f.package(
        "apps/app",
        "2.0.0-0",
        "    require \"database/postgres\" version=\">=2.0.0-0\"\n".to_owned()
            + &f.file("usr/bin/app", "app 2", "0755", "")?,
    )?;
    f.package(
        "apps/tool",
        "2.0.0-0",
        f.file("usr/bin/tool", "tool 2", "0755", "")?,
    )?;

    let excluded = BTreeSet::from(["database/*".to_owned()]);
    let mut held_back = Vec::new();
    let filtered = inspect_update(
        &f.root,
        UpdateDiagnostics {
            held_back: &mut held_back,
            explain: None,
            advisories: None,
        },
        UpdateSelection {
            exclude_packages: Some(&excluded),
            ..UpdateSelection::default()
        },
    )?;

    let changed: Vec<_> = filtered
        .package_changes()
        .iter()
        .map(|change| (change.name.as_str(), change.to.as_deref()))
        .collect();
    assert_eq!(changed, vec![("apps/tool", Some("2.0.0-0"))]);
    assert!(
        held_back.iter().any(|u| u.name == "database/postgres"
            && !u.live_only
            && u.reason.contains("Excluded"))
    );

    // Saved plan serialization + replay verification via apply must succeed and
    // preserve automatic mark on excluded automatic dependency database/client.
    let saved = serde_json::to_string(&filtered)?;
    let replayed: Plan = serde_json::from_str(&saved)?;
    apply(&f.root, &replayed)?;
    assert_eq!(fs::read_to_string(f.root.join("usr/bin/tool"))?, "tool 2");
    assert_eq!(fs::read_to_string(f.root.join("usr/bin/postgres"))?, "pg 1");
    assert_eq!(fs::read_to_string(f.root.join("usr/bin/app"))?, "app 1");
    let state = crate::image::Image::open_query(&f.root)?.state()?;
    assert!(!state.installed["database/client"].explicit);

    // Remove apps/app so both database/client and apps/unused-dep become unused
    // automatic dependencies. Autoremove with exclude="database/*" removes only
    // apps/unused-dep and keeps database/client automatic.
    apply(
        &f.root,
        &plan(
            &f.root,
            Request::Remove {
                packages: vec!["apps/app".into()],
            },
        )?,
    )?;
    let (cleanup, _) = crate::plan::plan_system(
        &f.root,
        Request::Autoremove,
        PlanOptions::default(),
        UpdateSelection {
            exclude_packages: Some(&excluded),
            ..UpdateSelection::default()
        },
    )?;
    let removed: Vec<_> = cleanup
        .package_changes()
        .iter()
        .map(|c| c.name.as_str())
        .collect();
    assert_eq!(removed, vec!["apps/unused-dep"]);
    apply(&f.root, &cleanup)?;
    let after_cleanup = crate::image::Image::open_query(&f.root)?.state()?;
    assert!(after_cleanup.installed.contains_key("database/client"));
    assert!(!after_cleanup.installed["database/client"].explicit);
    assert!(!after_cleanup.installed.contains_key("apps/unused-dep"));
    Ok(())
}

#[test]
fn exclude_holds_signed_release_profile_atomically_and_advisories_detect_matches() -> Result<()> {
    let f = Fixture::new()?;
    let extras = Fixture::new()?;
    extras.trust_publisher("extras")?;

    for (ver, content) in [
        ("1.0.0-0", "core 1"),
        ("2.0.0-0", "core 2"),
        ("3.0.0-0", "core 3"),
    ] {
        f.package(
            "base/core",
            ver,
            f.file("usr/share/base/core", content, "0644", "")?,
        )?;
    }
    for (ver, content) in [("1.0.0-0", "db 1"), ("2.0.0-0", "db 2")] {
        f.package(
            "database/server",
            ver,
            f.file("usr/bin/db-server", content, "0755", "")?,
        )?;
    }
    extras.package_as(
        "extras",
        "apps/local",
        "1.0.0-0",
        extras.file("usr/bin/local", "local 1", "0755", "")?,
    )?;

    let publish_profile = |core_ver: &str, db_ver: &str, advisory: &str| -> Result<()> {
        fs::write(
            f.repo.join("publish-policy.kdl"),
            format!(
                r#"schema-version 1 kind="publish-policy"
publisher "canopa" {{
    builder-key "builder.der"
    profile "server" architecture="x86_64" {{
        package "base/core@{core_ver}"
        package "database/server@{db_ver}"
{advisory}    }}
}}
"#,
            ),
        )?;
        let base = fs::read_to_string(f.repo.join("current"))?;
        let release = f.dir.path().join("release.kdl");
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
    publish_profile("1.0.0-0", "1.0.0-0", "")?;

    let config = f.dir.path().join("image.kdl");
    fs::write(
        &config,
        format!(
            r#"schema-version 1 kind="image-config"
architecture "x86_64"
release-profile "server"
publisher "canopa" {{ repository {:?}; trust-root {:?}; }}
"#,
            f.repo, f.trust,
        ),
    )?;
    create_configured_image(&f.root, &config)?;
    apply(&f.root, &plan(&f.root, Request::InstallProfile)?)?;
    crate::image::publishers::add_publisher(&f.root, "extras", &extras.repo, &extras.trust)?;
    apply(
        &f.root,
        &plan(
            &f.root,
            Request::Install {
                packages: vec!["apps/local".into()],
            },
        )?,
    )?;

    // No advisories match initially.
    assert!(crate::plan::matching_advisories(&f.root)?.is_empty());

    // Release 2 updates base/core with a security advisory, leaving database/server
    // untouched: matching_advisories reports the advisory AND exclude="database/*"
    // still allows the signed profile to advance.
    publish_profile(
        "2.0.0-0",
        "1.0.0-0",
        "        advisory \"CPS-2026-1\" package=\"base/core\" affected=\"<2.0.0-0\" summary=\"Fix core issue\"\n",
    )?;
    let advisories = crate::plan::matching_advisories(&f.root)?;
    assert_eq!(advisories.len(), 1);
    assert_eq!(advisories[0].id, "CPS-2026-1");

    let excluded = BTreeSet::from(["database/*".to_owned()]);
    let (rel2, _) = crate::plan::plan_system(
        &f.root,
        Request::Update,
        PlanOptions::default(),
        UpdateSelection {
            exclude_packages: Some(&excluded),
            ..UpdateSelection::default()
        },
    )?;
    assert_eq!(rel2.request, Request::UpdateProfile);
    apply(&f.root, &rel2)?;
    assert_eq!(
        fs::read_to_string(f.root.join("usr/share/base/core"))?,
        "core 2"
    );
    // Advisory is now resolved on the installed image.
    assert!(crate::plan::matching_advisories(&f.root)?.is_empty());

    // Release 3 updates BOTH base/core and database/server, while extras updates
    // apps/local. Excluding "database/*" must hold the signed profile atomically
    // at Release 2 while still upgrading apps/local.
    publish_profile("3.0.0-0", "2.0.0-0", "")?;
    extras.package_as(
        "extras",
        "apps/local",
        "2.0.0-0",
        extras.file("usr/bin/local", "local 2", "0755", "")?,
    )?;

    let (rel3_filtered, _) = crate::plan::plan_system(
        &f.root,
        Request::Update,
        PlanOptions::default(),
        UpdateSelection {
            exclude_packages: Some(&excluded),
            ..UpdateSelection::default()
        },
    )?;
    assert_eq!(rel3_filtered.request, Request::Update);
    let changed: Vec<_> = rel3_filtered
        .package_changes()
        .iter()
        .map(|c| (c.name.as_str(), c.to.as_deref()))
        .collect();
    assert_eq!(changed, vec![("apps/local", Some("2.0.0-0"))]);
    apply(&f.root, &rel3_filtered)?;
    assert_eq!(fs::read_to_string(f.root.join("usr/bin/local"))?, "local 2");
    assert_eq!(
        fs::read_to_string(f.root.join("usr/share/base/core"))?,
        "core 2"
    );
    assert_eq!(
        fs::read_to_string(f.root.join("usr/bin/db-server"))?,
        "db 1"
    );

    // Without exclusions, the signed profile advances to Release 3.
    let full = plan(&f.root, Request::Update)?;
    assert_eq!(full.request, Request::UpdateProfile);
    apply(&f.root, &full)?;
    assert_eq!(
        fs::read_to_string(f.root.join("usr/share/base/core"))?,
        "core 3"
    );
    assert_eq!(
        fs::read_to_string(f.root.join("usr/bin/db-server"))?,
        "db 2"
    );
    Ok(())
}

#[test]
fn a_verified_usr_stages_every_change_to_it() -> Result<()> {
    let f = Fixture::new()?;
    let publish = |version: &str| -> Result<()> {
        for (name, path) in [
            ("apps/tool", "usr/bin/tool"),
            ("apps/config", "etc/config"),
            // A path that only starts like /usr.
            ("apps/other", "usrlocal/other"),
        ] {
            f.package(name, version, f.file(path, version, "0644", "")?)?;
        }
        Ok(())
    };
    publish("1.0.0-0")?;
    f.create()?;
    let none = BTreeSet::new();
    let select = |live_only| UpdateSelection {
        live_only,
        verified_usr: true,
        ..UpdateSelection::default()
    };
    let install = |names: &[&str]| -> Result<Plan> {
        let request = Request::Install {
            packages: names.iter().map(|name| (*name).to_owned()).collect(),
        };
        let (plan, _) =
            crate::plan::plan_system(&f.root, request, PlanOptions::default(), select(false))?;
        Ok(plan)
    };
    assert_eq!(
        install(&["apps/config", "apps/other"])?.boot_reason(&none),
        None
    );
    let all = install(&["apps/tool", "apps/config", "apps/other"])?;
    let reason = all
        .boot_reason(&none)
        .context("the change was not staged")?;
    assert!(reason.contains("/usr is verified"), "{reason}");
    // The staged root is not running, and applies the plan as it was made.
    let staged = f.root.with_extension("staged");
    crate::boot::stage_directory_copy(&f.root, &staged, &all)?;
    apply(&f.root, &all)?;

    publish("2.0.0-0")?;
    let mut held_back = Vec::new();
    let diagnostics = UpdateDiagnostics {
        held_back: &mut held_back,
        explain: None,
        advisories: None,
    };
    let live = inspect_update(&f.root, diagnostics, select(true))?;
    assert_eq!(live.boot_reason(&none), None);
    let changed: Vec<_> = live
        .package_changes()
        .iter()
        .map(|change| change.name.as_str())
        .collect();
    assert_eq!(changed, ["apps/config", "apps/other"]);
    assert_eq!(held_back.len(), 1);
    assert_eq!(held_back[0].name, "apps/tool");
    apply(&f.root, &live)?;
    Ok(())
}

/// Needs fs-verity, as on Btrfs, so it does nothing on a temporary directory
/// without it.
#[test]
fn verify_reports_a_file_that_lost_its_seal() -> Result<()> {
    let f = Fixture::new()?;
    let files =
        f.file("usr/bin/tool", "tool", "0755", "")? + &f.file("usr/empty", "", "0644", "")?;
    f.package("apps/tool", "1.0.0-0", files)?;
    f.create()?;
    let request = Request::Install {
        packages: vec!["apps/tool".into()],
    };
    apply(&f.root, &plan(&f.root, request)?)?;
    let tool = f.root.join("usr/bin/tool");
    if let Err(error) = crate::verity::seal(&fs::File::open(&tool)?) {
        eprintln!("skipped: {error:#}");
        return Ok(());
    }
    fs::write(f.root.join(crate::boot::usr_index::INDEX), "")?;
    assert!(crate::verify(&f.root)?.is_empty());

    let copy = f.root.join("usr/bin/copy");
    fs::copy(&tool, &copy)?;
    fs::rename(&copy, &tool)?;
    let findings = crate::verify(&f.root)?;
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].code, Code::Unsealed);
    assert_eq!(findings[0].path.as_deref(), Some("usr/bin/tool"));
    // Staging, which seals the file again, starts with a quick verification.
    assert!(crate::verify_quick(&f.root)?.is_empty());
    Ok(())
}
