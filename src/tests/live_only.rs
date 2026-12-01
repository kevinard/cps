use std::collections::BTreeSet;

use super::*;
use crate::{
    create_configured_image,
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
        let release = f._dir.path().join("release.kdl");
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

    let config = f._dir.path().join("image.kdl");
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
