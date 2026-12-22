//! Release tracks: a publisher's separate catalog lineages, how a repository
//! branches into a new one, and how images follow and switch tracks.

use super::*;
use crate::image::publishers::{TrackDowngrade, TrackSwitch};
use crate::model::Track;

const COMPOSITOR_NAME: &str = "desktop/compositor";
const OTHER: &str = "apps/other";

fn track(name: &str) -> Track {
    name.parse().unwrap()
}

/// Publish `name` at `version` into `repo` with the fixture's key.
fn publish_to(f: &Fixture, repo: &Path, name: &str, version: &str, actions: String) -> Result<()> {
    fs::write(
        &f.recipe,
        format!(
            "schema-version 1 kind=\"package-manifest\"\npackage {name:?} publisher=\"canopa\" version={version:?} {{\n{actions}}}\n"
        ),
    )?;
    publish(repo, &f.proto, &f.recipe, &f.private)?;
    Ok(())
}

fn current(repo: &Path) -> Result<String> {
    Ok(fs::read_to_string(repo.join("current"))?.trim().to_owned())
}

fn installed_version(root: &Path, name: &str) -> Result<Option<String>> {
    let state = crate::image::Image::open_query(root)?.state()?;
    Ok(state
        .installed
        .get(name)
        .map(|package| package.published.manifest.version.to_string()))
}

fn install(root: &Path, name: &str) -> Result<()> {
    apply(
        root,
        &plan(
            root,
            Request::Install {
                packages: vec![name.to_owned()],
            },
        )?,
    )?;
    Ok(())
}

fn upgrade(root: &Path) -> Result<()> {
    apply(root, &plan(root, Request::Update)?)?;
    Ok(())
}

/// An image config that follows `track` of canopa from `repo`.
fn follow(f: &Fixture, name: &str, repo: &Path, track: &str) -> Result<PathBuf> {
    let config = f.dir.path().join(format!("{name}.kdl"));
    fs::write(
        &config,
        format!(
            "schema-version 1 kind=\"image-config\"\narchitecture \"x86_64\"\npublisher \"canopa\" track={track:?} {{ repository {repo:?}; trust-root {:?}; }}\n",
            f.trust
        ),
    )?;
    let root = f.dir.path().join(name);
    create_configured_image(&root, &config)?;
    Ok(root)
}

fn switch<'a>(name: &'a str, track: &'a Track, repo: &'a Path) -> TrackSwitch<'a> {
    TrackSwitch {
        name,
        track,
        repo,
        allow_downgrade: false,
        dry_run: false,
    }
}

#[test]
fn a_branch_starts_a_track_with_the_same_packages_under_the_same_ids() -> Result<()> {
    let f = Fixture::new()?;
    f.package(
        COMPOSITOR_NAME,
        "1.0.0-0",
        f.file(COMPOSITOR, "v1", "0755", "")?,
    )?;
    let base = current(&f.repo)?;
    let lts = f.dir.path().join("canopa-2027");
    let key = read_trust_root(&f.trust)?;

    let error =
        crate::branch_catalog(&f.repo, &lts, &f.private, &base, &Track::default()).unwrap_err();
    assert!(
        format!("{error:#}").contains("rolling is the default"),
        "{error:#}"
    );
    let branched = crate::branch_catalog(&f.repo, &lts, &f.private, &base, &track("2027"))?;
    assert_eq!(current(&lts)?, branched);
    let error =
        crate::branch_catalog(&f.repo, &lts, &f.private, &base, &track("2028")).unwrap_err();
    assert!(
        format!("{error:#}").contains("already has catalogs"),
        "{error:#}"
    );

    let (rolling, _) = crate::repo::read_current_catalog(&f.repo, "canopa", &key)?;
    let (branch, _) = crate::repo::read_current_catalog(&lts, "canopa", &key)?;
    assert_eq!(branch.track(), &track("2027"));
    assert_eq!(branch.sequence(), rolling.sequence() + 1);
    assert_eq!(
        crate::repo::catalog_index(&lts, "canopa", &key, None)?.entries,
        crate::repo::catalog_index(&f.repo, "canopa", &key, None)?.entries,
    );
    crate::release::verify_objects(&lts, "canopa", &f.trust, None)?;

    // The track continues with ordinary publications.
    publish_to(
        &f,
        &lts,
        COMPOSITOR_NAME,
        "1.0.0-0.2027.1",
        f.file(COMPOSITOR, "fix", "0755", "")?,
    )?;
    let (branch, _) = crate::repo::read_current_catalog(&lts, "canopa", &key)?;
    assert_eq!(branch.track(), &track("2027"));
    Ok(())
}

#[test]
fn images_accept_only_the_track_they_follow() -> Result<()> {
    let f = Fixture::new()?;
    f.package(
        COMPOSITOR_NAME,
        "1.0.0-0",
        f.file(COMPOSITOR, "v1", "0755", "")?,
    )?;
    let lts = f.dir.path().join("canopa-2027");
    crate::branch_catalog(
        &f.repo,
        &lts,
        &f.private,
        &current(&f.repo)?,
        &track("2027"),
    )?;

    // A catalog of another track is refused, even when validly signed.
    let mismatched = follow(&f, "mismatched", &f.repo, "2027")?;
    let error = plan(
        &mismatched,
        Request::Install {
            packages: vec![COMPOSITOR_NAME.to_owned()],
        },
    )
    .unwrap_err();
    assert!(
        format!("{error:#}")
            .contains("belongs to track rolling, but the publisher follows track 2027"),
        "{error:#}"
    );

    let stable = follow(&f, "stable", &lts, "2027")?;
    install(&stable, COMPOSITOR_NAME)?;
    assert_eq!(crate::list_publishers(&stable)?[0].track, "2027");
    f.create()?;
    install(&f.root, COMPOSITOR_NAME)?;
    for (root, repo, other) in [(&f.root, &lts, "2027"), (&stable, &f.repo, "rolling")] {
        let error = crate::set_publisher_repositories(root, &[("canopa".to_owned(), repo.clone())])
            .unwrap_err();
        assert!(
            format!("{error:#}").contains(&format!("belongs to track {other}")),
            "{error:#}"
        );
    }
    Ok(())
}

#[test]
fn set_track_refuses_downgrades_and_the_next_upgrade_moves_packages() -> Result<()> {
    let f = Fixture::new()?;
    f.package(
        COMPOSITOR_NAME,
        "1.0.0-0",
        f.file(COMPOSITOR, "v1", "0755", "")?,
    )?;
    let lts = f.dir.path().join("canopa-2027");
    crate::branch_catalog(
        &f.repo,
        &lts,
        &f.private,
        &current(&f.repo)?,
        &track("2027"),
    )?;
    publish_to(
        &f,
        &lts,
        COMPOSITOR_NAME,
        "1.0.0-0.2027.1",
        f.file(COMPOSITOR, "fix", "0755", "")?,
    )?;
    // Rolling moves on, so its sequence passes the branch's.
    for version in ["1.0.0-0", "2.0.0-0", "3.0.0-0"] {
        f.package(OTHER, version, String::new())?;
    }
    f.create()?;
    install(&f.root, COMPOSITOR_NAME)?;
    install(&f.root, OTHER)?;
    let settings = || crate::image::Image::open_query(&f.root)?.settings();
    let before = settings()?;

    // The branch never offered apps/other.
    let lts_track = track("2027");
    let dropped = vec![TrackDowngrade {
        name: OTHER.to_owned(),
        installed: "3.0.0-0".to_owned(),
        available: None,
    }];
    let dry_run = TrackSwitch {
        dry_run: true,
        ..switch("canopa", &lts_track, &lts)
    };
    assert_eq!(crate::set_publisher_track(&f.root, &dry_run)?, dropped);
    assert_eq!(settings()?, before);
    let error =
        crate::set_publisher_track(&f.root, &switch("canopa", &lts_track, &lts)).unwrap_err();
    assert!(
        format!("{error:#}").contains("apps/other 3.0.0-0 -> (not offered)"),
        "{error:#}"
    );
    assert_eq!(settings()?, before);

    apply(
        &f.root,
        &plan(
            &f.root,
            Request::Remove {
                packages: vec![OTHER.to_owned()],
            },
        )?,
    )?;
    let saved = plan(&f.root, Request::Update)?;
    assert!(crate::set_publisher_track(&f.root, &switch("canopa", &lts_track, &lts))?.is_empty());
    assert_eq!(crate::list_publishers(&f.root)?[0].track, "2027");
    assert!(
        apply(&f.root, &saved)
            .unwrap_err()
            .to_string()
            .contains("publisher configuration changed")
    );
    // The branch's lower sequence does not count as a rollback.
    upgrade(&f.root)?;
    assert_eq!(
        installed_version(&f.root, COMPOSITOR_NAME)?.as_deref(),
        Some("1.0.0-0.2027.1")
    );
    crate::verify_pristine(&f.root)?;

    // Rolling lacks the branch's fix until it publishes a newer version.
    let rolling = Track::default();
    let error =
        crate::set_publisher_track(&f.root, &switch("canopa", &rolling, &f.repo)).unwrap_err();
    assert!(
        format!("{error:#}").contains("desktop/compositor 1.0.0-0.2027.1 -> 1.0.0-0"),
        "{error:#}"
    );
    f.package(
        COMPOSITOR_NAME,
        "1.0.0-1",
        f.file(COMPOSITOR, "v1-fixed", "0755", "")?,
    )?;
    crate::set_publisher_track(&f.root, &switch("canopa", &rolling, &f.repo))?;
    upgrade(&f.root)?;
    assert_eq!(
        installed_version(&f.root, COMPOSITOR_NAME)?.as_deref(),
        Some("1.0.0-1")
    );
    Ok(())
}

#[test]
fn an_ended_track_names_its_successor_in_every_later_catalog() -> Result<()> {
    let f = Fixture::new()?;
    f.package(
        COMPOSITOR_NAME,
        "1.0.0-0",
        f.file(COMPOSITOR, "v1", "0755", "")?,
    )?;
    let lts = f.dir.path().join("canopa-2027");
    crate::branch_catalog(
        &f.repo,
        &lts,
        &f.private,
        &current(&f.repo)?,
        &track("2027"),
    )?;
    let stable = follow(&f, "stable", &lts, "2027")?;
    install(&stable, COMPOSITOR_NAME)?;
    assert!(crate::image::publishers::ended_tracks(&stable)?.is_empty());

    let base = current(&lts)?;
    let error = crate::end_track(&lts, "canopa", &f.private, &base, &track("2027")).unwrap_err();
    assert!(
        format!("{error:#}").contains("cannot succeed itself"),
        "{error:#}"
    );
    let ended = crate::end_track(&lts, "canopa", &f.private, &base, &Track::default())?;
    assert_eq!(
        crate::end_track(&lts, "canopa", &f.private, &ended, &Track::default())?,
        ended
    );
    let error = crate::end_track(&lts, "canopa", &f.private, &ended, &track("2029")).unwrap_err();
    assert!(
        format!("{error:#}").contains("already ended with successor rolling"),
        "{error:#}"
    );

    // Fixes can still be published, and they keep the mark.
    publish_to(
        &f,
        &lts,
        COMPOSITOR_NAME,
        "1.0.0-0.2027.1",
        f.file(COMPOSITOR, "fix", "0755", "")?,
    )?;
    let key = read_trust_root(&f.trust)?;
    let (catalog, _) = crate::repo::read_current_catalog(&lts, "canopa", &key)?;
    assert_eq!(catalog.end_of_life(), Some(&Track::default()));
    assert_eq!(
        crate::image::publishers::ended_tracks(&stable)?,
        vec![crate::image::publishers::EndedTrack {
            publisher: "canopa".to_owned(),
            track: "2027".to_owned(),
            successor: "rolling".to_owned(),
        }]
    );
    upgrade(&stable)?;
    Ok(())
}

#[test]
fn set_track_can_follow_a_mirror_of_the_new_track() -> Result<()> {
    let f = Fixture::new()?;
    f.package(
        COMPOSITOR_NAME,
        "1.0.0-0",
        f.file(COMPOSITOR, "v1", "0755", "")?,
    )?;
    let lts = f.dir.path().join("canopa-2027");
    crate::branch_catalog(
        &f.repo,
        &lts,
        &f.private,
        &current(&f.repo)?,
        &track("2027"),
    )?;
    publish_to(
        &f,
        &lts,
        COMPOSITOR_NAME,
        "1.0.0-0.2027.1",
        f.file(COMPOSITOR, "fix", "0755", "")?,
    )?;
    let work = f.dir.path();
    let anchor = work.join("root.json");
    let tuf_key = work.join("tuf-key.der");
    sign_root(&anchor, &tuf_key, None)?;
    let mirror = work.join("mirror-2027");
    fs::create_dir(&mirror)?;
    let export = mirror.join("export");
    crate::release::export(&lts, "canopa", &f.trust, &export)?;
    let fresh = Timestamp::now().checked_add(jiff::Span::new().hours(24))?;
    tuf::sign_export(
        &export,
        &mirror,
        1,
        fresh,
        &anchor,
        &tuf_key,
        PathExists::Fail,
    )?;
    let url = Url::from_directory_path(&mirror).unwrap();
    let url = url.as_str().trim_end_matches('/');

    f.create()?;
    install(&f.root, COMPOSITOR_NAME)?;
    let cache = work.join("cache-2027");
    let lts_track = track("2027");
    let (synced, downgrades) = crate::set_publisher_track_from_url(
        &f.root,
        &switch("canopa", &lts_track, &cache),
        url,
        &anchor,
    )?;
    assert!(downgrades.is_empty());
    assert_eq!(synced, cache);
    let publishers = crate::list_publishers(&f.root)?;
    assert_eq!(
        (publishers[0].track.as_str(), &publishers[0].repository),
        ("2027", &cache)
    );
    // A mirror cache fetches payloads on demand.
    let next = plan(&f.root, Request::Update)?;
    fetch_plan(&f.root, &next)?;
    apply(&f.root, &next)?;
    assert_eq!(
        installed_version(&f.root, COMPOSITOR_NAME)?.as_deref(),
        Some("1.0.0-0.2027.1")
    );
    Ok(())
}

#[test]
fn a_profile_image_moves_to_the_profile_of_its_new_track() -> Result<()> {
    let f = Fixture::new()?;
    for version in ["1.0.0-0", "1.0.0-1"] {
        f.package(
            COMPOSITOR_NAME,
            version,
            f.file(COMPOSITOR, version, "0755", "")?,
        )?;
    }
    let release = f.dir.path().join("refresh.kdl");
    let publish_profile = |version: &str| -> Result<String> {
        fs::write(
            f.repo.join("publish-policy.kdl"),
            format!(
                "schema-version 1 kind=\"publish-policy\"\npublisher \"canopa\" {{\n    builder-key \"unused.der\"\n    profile \"desktop\" architecture=\"x86_64\" {{\n        package \"{COMPOSITOR_NAME}@{version}\"\n    }}\n}}\n"
            ),
        )?;
        fs::write(
            &release,
            format!(
                "schema-version 1 kind=\"publish-release\"\nrelease \"canopa\" base-sha256={:?} refresh-profiles=#true\n",
                current(&f.repo)?
            ),
        )?;
        publish_release(&f.repo, &f.private, &release)
    };
    // The branch keeps the profile of the catalog it starts from.
    let lts = f.dir.path().join("canopa-2027");
    let branch_point = publish_profile("1.0.0-0")?;
    crate::branch_catalog(&f.repo, &lts, &f.private, &branch_point, &track("2027"))?;
    publish_profile("1.0.0-1")?;

    let config = f.dir.path().join("stable.kdl");
    fs::write(
        &config,
        format!(
            "schema-version 1 kind=\"image-config\"\narchitecture \"x86_64\"\nrelease-profile \"desktop\"\npublisher \"canopa\" track=\"2027\" {{ repository {lts:?}; trust-root {:?}; }}\n",
            f.trust
        ),
    )?;
    create_configured_image(&f.root, &config)?;
    apply(&f.root, &plan(&f.root, Request::InstallProfile)?)?;
    assert_eq!(
        installed_version(&f.root, COMPOSITOR_NAME)?.as_deref(),
        Some("1.0.0-0")
    );

    let rolling = Track::default();
    crate::set_publisher_track(&f.root, &switch("canopa", &rolling, &f.repo))?;
    // Local requests keep the applied profile, which the new track does not
    // sign, so they wait for the upgrade.
    let install = Request::Install {
        packages: vec![COMPOSITOR_NAME.to_owned()],
    };
    let error = plan(&f.root, install).unwrap_err();
    assert!(
        format!("{error:#}").contains(
            "canopa now follows track rolling; apply its signed profile with cps upgrade first"
        ),
        "{error:#}"
    );
    upgrade(&f.root)?;
    assert_eq!(
        installed_version(&f.root, COMPOSITOR_NAME)?.as_deref(),
        Some("1.0.0-1")
    );
    let lts_track = track("2027");
    let error =
        crate::set_publisher_track(&f.root, &switch("canopa", &lts_track, &lts)).unwrap_err();
    assert!(
        format!("{error:#}").contains("desktop/compositor 1.0.0-1 -> 1.0.0-0"),
        "{error:#}"
    );
    Ok(())
}
