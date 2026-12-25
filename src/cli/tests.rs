use clap::{CommandFactory, Parser, error::ErrorKind};

use super::Cli;

fn parse(args: &[&str]) -> Result<(), clap::Error> {
    let cli = Cli::try_parse_from(std::iter::once("cps").chain(args.iter().copied()))?;
    super::check_usage(&cli.command)
}

#[test]
fn command_line_is_consistent() {
    super::cli().debug_assert();
}

#[test]
fn prepared_trials_are_staged_selected_and_cancelled_by_plan_id() {
    let id = "a".repeat(64);
    for args in [
        vec!["apply", "--no-select", "plan.json"],
        vec!["boot", "activate", "--prepared", &id],
        vec![
            "boot",
            "activate",
            "--prepared",
            &id,
            "-n",
            "--json",
            "--paths",
        ],
        vec!["boot", "discard-trial", "--prepared", &id],
        vec!["boot", "discard-trial"],
    ] {
        assert!(parse(&args).is_ok(), "{args:?}: {:?}", parse(&args));
    }
    for args in [
        vec!["apply", "--no-select", "--dry-run", "plan.json"],
        vec!["boot", "activate", "--prepared", &id, "before-update"],
        vec!["boot", "activate", "--prepared", &id, "--root", "/volume/@"],
        vec!["boot", "activate", "--prepared", &id, "--esp", "/efi"],
    ] {
        assert!(parse(&args).is_err(), "{args:?}");
    }
}

#[test]
fn boot_activation_accepts_an_environment_or_explicit_root() {
    for args in [
        vec!["boot", "activate", "before-update"],
        vec!["boot", "activate", "-n", "--json", "before-update"],
        vec!["boot", "rollback", "-n", "--paths"],
        vec![
            "boot",
            "activate",
            "before-update",
            "--esp",
            "/efi",
            "--btrfs-volume",
            "/volume",
        ],
        vec![
            "boot",
            "activate",
            "--root",
            "/volume/@",
            "--esp",
            "/efi",
            "--btrfs-volume",
            "/volume",
            "--known-good",
        ],
    ] {
        assert!(parse(&args).is_ok(), "{args:?}: {:?}", parse(&args));
    }
    for args in [
        vec!["boot", "activate"],
        vec!["boot", "activate", "--root", "/volume/@"],
        vec!["boot", "activate", "before-update", "--known-good"],
        vec!["boot", "activate", "--paths", "before-update"],
        vec!["boot", "rollback", "before-update"],
        vec![
            "boot",
            "activate",
            "--dry-run",
            "--root",
            "/volume/@",
            "--esp",
            "/efi",
            "--btrfs-volume",
            "/volume",
        ],
        vec![
            "boot",
            "activate",
            "before-update",
            "--root",
            "/volume/@",
            "--esp",
            "/efi",
            "--btrfs-volume",
            "/volume",
        ],
    ] {
        assert!(parse(&args).is_err(), "{args:?}");
    }
}

#[test]
fn build_dependency_install_requires_packages_and_conflicts_with_other_modes() {
    for args in [
        vec!["install", "--build-deps", "apps/tool"],
        vec!["install", "--build-deps", "apps/tool@1.0.0-0", "apps/other"],
        vec![
            "install",
            "--root",
            "image",
            "--build-deps",
            "--dry-run",
            "--save-plan",
            "plan.json",
            "apps/tool",
        ],
    ] {
        assert!(parse(&args).is_ok(), "{args:?}");
    }
    assert_eq!(
        parse(&["install", "--build-deps"]).unwrap_err().kind(),
        ErrorKind::MissingRequiredArgument
    );
    for extra in [
        vec!["--exact"],
        vec!["--root", "image", "--profile"],
        vec!["--root", "image", "--lock", "lock.json"],
        vec![
            "--git",
            "https://example.org/tool.git",
            "--track-branch",
            "main",
        ],
    ] {
        let mut args = vec!["install", "--build-deps", "apps/tool"];
        args.extend(extra);
        assert_eq!(
            parse(&args).unwrap_err().kind(),
            ErrorKind::ArgumentConflict,
            "{args:?}"
        );
    }
}

#[test]
fn help_lists_every_command_in_one_group() {
    let command = Cli::command();
    let mut grouped: Vec<_> = super::COMMAND_GROUPS
        .iter()
        .flat_map(|(_, names)| names.iter().copied())
        .collect();
    let mut commands: Vec<_> = command
        .get_subcommands()
        .map(|subcommand| subcommand.get_name())
        .collect();
    grouped.sort_unstable();
    commands.sort_unstable();
    assert_eq!(grouped, commands);
}

#[test]
fn builder_signing_works_with_or_without_reproducibility_check() {
    let build = |extra: &[&str]| {
        let mut args = vec![
            "build",
            "--toolchain-config",
            "t.kdl",
            "--sources",
            "s",
            "--output",
            "o",
            "--key",
            "k.der",
        ];
        args.extend_from_slice(extra);
        args.push("r.kdl");
        parse(&args)
    };
    assert!(build(&[]).is_ok());
    assert!(build(&["--check-reproducible"]).is_ok());
}

#[test]
fn build_publish_and_generate_flags_have_help() {
    let mut cli = Cli::command();
    for path in [
        &["build"][..],
        &["publish", "manifests"],
        &["publish", "bundle"],
        &["manifest", "generate"],
    ] {
        let mut command = &mut cli;
        for name in path {
            command = command.find_subcommand_mut(name).unwrap();
        }
        for arg in command.get_arguments() {
            if !matches!(arg.get_id().as_str(), "help" | "version") {
                assert!(
                    arg.get_help().is_some(),
                    "{path:?} {} has no help",
                    arg.get_id()
                );
            }
        }
    }
}

#[test]
fn boot_help_describes_every_option() {
    let mut command = Cli::command();
    for (path, args) in [
        (["boot", "list"], ["esp", "config"].as_slice()),
        (
            ["boot", "destroy"],
            &["environment", "esp", "btrfs_volume", "dry_run"],
        ),
        (
            ["boot", "rollback"],
            &["esp", "btrfs_volume", "dry_run", "paths", "json"],
        ),
        (
            ["image", "disk"],
            &[
                "btrfs_volume",
                "root",
                "environments",
                "disk",
                "root_partuuid",
                "output",
                "kernel",
                "initrd",
                "options",
            ],
        ),
    ] {
        let subcommand = command
            .find_subcommand_mut(path[0])
            .unwrap()
            .find_subcommand(path[1])
            .unwrap();
        for arg in args.iter() {
            let arg = subcommand
                .get_arguments()
                .find(|candidate| candidate.get_id() == *arg)
                .unwrap();
            assert!(
                arg.get_help().is_some(),
                "{path:?} {} has no help",
                arg.get_id()
            );
        }
    }
}

#[test]
fn config_resolve_takes_only_the_options_it_uses() {
    let resolve = ["config", "resolve", "--take", "vendor", "/etc/a.conf"];
    parse(&[&resolve[..], &["-n", "--save-plan", "p"]].concat()).unwrap();
    for option in ["--stage", "--no-recommends"] {
        let error = parse(&[&resolve[..], &[option]].concat()).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::UnknownArgument);
    }
}

#[test]
fn rollback_preview_options_require_dry_run() {
    let error = parse(&["boot", "rollback", "--paths"]).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::MissingRequiredArgument);
    parse(&["boot", "rollback", "--dry-run", "--paths"]).unwrap();
    parse(&[
        "boot",
        "rollback",
        "--esp",
        "/efi",
        "--btrfs-volume",
        "/v",
        "-n",
        "--json",
    ])
    .unwrap();
}

#[test]
fn boot_activate_takes_one_artifact_mode() {
    let activate = [
        "boot",
        "activate",
        "--root",
        "r",
        "--btrfs-volume",
        "v",
        "--esp",
        "e",
    ];
    let error = parse(&[&activate[..], &["--uki", "--uefi"]].concat());
    assert_eq!(error.unwrap_err().kind(), ErrorKind::ArgumentConflict);
    parse(&[&activate[..], &["--uefi"]].concat()).unwrap();
    parse(&[&activate[..], &["--auto-staged"]].concat()).unwrap();
    let error = parse(&[&activate[..], &["--known-good", "--auto-staged"]].concat());
    assert_eq!(error.unwrap_err().kind(), ErrorKind::ArgumentConflict);
}

#[test]
fn a_git_dry_run_cannot_save_a_plan() {
    let git = ["--git", "u", "--commit", "c"];
    let error = parse(&[&["install", "-n", "--save-plan", "p"], &git[..]].concat());
    assert_eq!(error.unwrap_err().kind(), ErrorKind::ArgumentConflict);
    parse(&[&["install", "-n"], &git[..]].concat()).unwrap();
    parse(&[&["install", "--save-plan", "p"], &git[..]].concat()).unwrap();
}

#[test]
fn live_only_options_reject_an_offline_image() {
    for args in [
        ["install", "--root", "img", "--stage", "pkg"].as_slice(),
        &["install", "--root", "img", "--no-refresh", "pkg"],
        &["upgrade", "--root", "img", "--base-only"],
        &["upgrade", "--root", "img", "--check"],
        &["install", "--root", "img", "--config", "c.kdl", "pkg"],
        &["install", "--root", "img", "--git", "u", "--commit", "c"],
    ] {
        let error = parse(args).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::ArgumentConflict, "{args:?}");
    }
    parse(&["install", "--root", "img", "-n", "--save-plan", "p", "pkg"]).unwrap();
    parse(&["install", "--root", "img", "--profile", "-y"]).unwrap();
    parse(&["freeze", "--root", "img", "--reason", "why", "pkg@1"]).unwrap();
    parse(&["upgrade", "--check", "--json", "--explain", "pkg"]).unwrap();
    parse(&["upgrade", "--live-only"]).unwrap();
    parse(&["upgrade", "--live-only", "-y"]).unwrap();
    parse(&["upgrade", "--live-only", "-n", "--save-plan", "p"]).unwrap();
    parse(&["upgrade", "--check", "--live-only", "--json"]).unwrap();
    parse(&["upgrade", "--fetch-only"]).unwrap();
    parse(&["upgrade", "--fetch-only", "--save-plan", "p"]).unwrap();
    parse(&["upgrade", "--fetch-only", "--live-only"]).unwrap();
    parse(&["upgrade", "--fetch-only", "--root", "img"]).unwrap();
    parse(&["upgrade", "--unattended"]).unwrap();
    parse(&["upgrade", "--unattended", "--no-stage"]).unwrap();
    parse(&[
        "upgrade",
        "--unattended",
        "--no-stage",
        "--dry-run",
        "--no-refresh",
        "--base-only",
    ])
    .unwrap();
    assert_eq!(
        parse(&["upgrade", "--no-stage"]).unwrap_err().kind(),
        ErrorKind::MissingRequiredArgument
    );
    for args in [
        ["upgrade", "--root", "img", "--live-only"].as_slice(),
        &["upgrade", "--live-only", "--stage"],
        &["upgrade", "--live-only", "--unattended"],
        &["upgrade", "--fetch-only", "--check"],
        &["upgrade", "--fetch-only", "--dry-run"],
        &["upgrade", "--fetch-only", "--yes"],
        &["upgrade", "--fetch-only", "--stage"],
        &["upgrade", "--fetch-only", "--unattended"],
        &["upgrade", "--root", "img", "--unattended"],
        &["upgrade", "--unattended", "--check"],
        &["upgrade", "--unattended", "--stage"],
        &["upgrade", "--unattended", "--yes"],
        &["upgrade", "--unattended", "--save-plan", "p"],
    ] {
        let error = parse(args).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::ArgumentConflict, "{args:?}");
    }
}

#[test]
fn install_needs_packages_or_another_source() {
    let error = parse(&["install"]).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::MissingRequiredArgument);
    assert!(parse(&["install", "--root", "img", "--profile", "pkg"]).is_err());
    parse(&["install", "--lock", "l.json", "--root", "img"]).unwrap();
}

#[test]
fn review_follow_ups_parse() {
    parse(&["verify", "apps/htop", "--path", "usr/bin/htop"]).unwrap();
    parse(&["status", "--json"]).unwrap();
    parse(&["status", "--root", "img", "--plan", "p.json", "--json"]).unwrap();
    parse(&["history", "--json", "0123"]).unwrap();
    parse(&["list", "htop", "lib*"]).unwrap();
    parse(&["info", "--manifest", "apps/htop"]).unwrap();
    parse(&["image", "lock", "--export", "out"]).unwrap();
    parse(&[
        "repo",
        "export",
        "--repo",
        "r",
        "--trust-root",
        "t",
        "-o",
        "out",
    ])
    .unwrap();
    parse(&["build", "-o", "out", "r.kdl"]).unwrap();
    parse(&["freeze", "--stage", "apps/htop"]).unwrap();
    for args in [
        ["info", "--manifest", "--json", "apps/htop"].as_slice(),
        &["install", "--profile"],
        &["install", "--lock", "l.json"],
        &["remove", "--no-refresh", "apps/htop"],
        &["build", "--repo", "r", "-o", "out", "r.kdl"],
    ] {
        assert!(parse(args).is_err(), "{args:?}");
    }
}

#[test]
fn list_patterns_match_names_or_their_last_component() {
    for (pattern, name, expected) in [
        ("htop", "apps/htop", true),
        ("apps/htop", "apps/htop", true),
        ("lib*", "library/libc", true),
        ("library/*", "library/libc", true),
        ("h?op", "apps/htop", true),
        ("top", "apps/htop", false),
        ("apps", "apps/htop", false),
        (&"*".repeat(64), "apps/htop", true),
        (&("*".repeat(64) + "x"), &"a".repeat(64), false),
    ] {
        assert_eq!(
            super::query::name_matches(pattern, name),
            expected,
            "{pattern} {name}"
        );
    }
}

#[test]
fn repo_sync_takes_a_base_url_or_both_directories() {
    let sync = |extra: &[&str]| {
        let mut args = vec![
            "repo",
            "sync",
            "--repo",
            "r",
            "--tuf-root",
            "root.json",
            "--trust-root",
            "trust.json",
        ];
        args.extend_from_slice(extra);
        parse(&args)
    };
    sync(&["--url", "https://m.example/"]).unwrap();
    sync(&[
        "--url",
        "https://m.example/",
        "--fallback-url",
        "https://origin.example/",
    ])
    .unwrap();
    sync(&["--metadata", "file:///m/", "--targets", "file:///t/"]).unwrap();
    assert!(sync(&[]).is_err());
    assert!(sync(&["--metadata", "file:///m/"]).is_err());
    assert!(sync(&["--url", "https://m/", "--metadata", "m", "--targets", "t"]).is_err());
    parse(&["publisher", "mirror", "rank", "canopa"]).unwrap();
    parse(&["publisher", "mirror", "list", "--json"]).unwrap();
}

#[test]
fn unattended_reboot_guards_enforce_window_and_active_user_checks() {
    use crate::kdl_format::{RebootWindow, UnattendedUpgradeConfig};

    let mut policy = UnattendedUpgradeConfig {
        reboot_window: Some(RebootWindow::parse("02:00-05:00").unwrap()),
        reboot_with_users: false,
        ..UnattendedUpgradeConfig::default()
    };

    // Outside window defers before consulting active sessions.
    let reason =
        super::change::check_reboot_guards(&policy, jiff::civil::time(1, 59, 0, 0), || {
            panic!("should not check sessions outside reboot-window")
        });
    assert!(reason.as_deref().is_some_and(|r| r.contains("02:00-05:00")));

    // Inside window with active users defers.
    let reason =
        super::change::check_reboot_guards(&policy, jiff::civil::time(3, 0, 0, 0), || Ok(true));
    assert!(
        reason
            .as_deref()
            .is_some_and(|r| r.contains("reboot-with-users"))
    );

    // Inside window when session check fails defers safely.
    let reason = super::change::check_reboot_guards(&policy, jiff::civil::time(3, 0, 0, 0), || {
        Err(anyhow::anyhow!("logind unavailable"))
    });
    assert!(
        reason
            .as_deref()
            .is_some_and(|r| r.contains("logind unavailable"))
    );

    // Inside window with no active users allows reboot.
    assert!(
        super::change::check_reboot_guards(&policy, jiff::civil::time(3, 0, 0, 0), || Ok(false))
            .is_none()
    );

    // reboot-with-users #true skips the session check inside the window.
    policy.reboot_with_users = true;
    assert!(
        super::change::check_reboot_guards(&policy, jiff::civil::time(4, 59, 0, 0), || panic!(
            "should not check sessions when reboot-with-users is #true"
        ),)
        .is_none()
    );
}

#[test]
fn format_bytes_and_prefetched_upgrade_status_lines() {
    use crate::system::PrefetchedUpgrade;

    assert_eq!(super::change::format_bytes(512), "512 B");
    assert_eq!(super::change::format_bytes(2048), "2.0 KiB");
    assert_eq!(super::change::format_bytes(5 * 1024 * 1024), "5.0 MiB");
    assert_eq!(
        super::change::format_bytes(2 * 1024 * 1024 * 1024),
        "2.0 GiB"
    );

    let staged = PrefetchedUpgrade {
        base_revision: 7,
        packages: 3,
        summary: "3 packages updated".into(),
        reboot_required: true,
        reboot_reason: Some("core/kernel requires a reboot".into()),
    };
    assert_eq!(
        super::transaction::format_prefetched_upgrade_line(&staged),
        "Pre-fetched upgrade ready (3 packages updated; reboot required because core/kernel requires a reboot). Run cps upgrade to apply."
    );

    let live = PrefetchedUpgrade {
        base_revision: 7,
        packages: 1,
        summary: "1 package updated".into(),
        reboot_required: false,
        reboot_reason: None,
    };
    assert_eq!(
        super::transaction::format_prefetched_upgrade_line(&live),
        "Pre-fetched upgrade ready (1 package updated). Run cps upgrade to apply."
    );
}

#[test]
fn broken_pipe_detection_matches_io_and_json_errors() {
    let io_pipe = anyhow::Error::new(std::io::Error::new(
        std::io::ErrorKind::BrokenPipe,
        "broken pipe",
    ));
    assert!(super::is_broken_pipe(&io_pipe));
    assert!(super::is_broken_pipe(&io_pipe.context("writing output")));

    let io_other = anyhow::Error::new(std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        "denied",
    ));
    assert!(!super::is_broken_pipe(&io_other));

    struct BrokenWriter;
    impl std::io::Write for BrokenWriter {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "broken pipe",
            ))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let json_pipe: anyhow::Error = serde_json::to_writer(BrokenWriter, &serde_json::json!([1]))
        .unwrap_err()
        .into();
    assert!(super::is_broken_pipe(&json_pipe));
}

#[test]
fn read_only_classification_excludes_mutating_commands() {
    let parse_cmd = |args: &[&str]| {
        Cli::try_parse_from(std::iter::once("cps").chain(args.iter().copied()))
            .unwrap()
            .command
    };
    for args in [
        &["contents", "--root", "img", "pkg"][..],
        &["list", "--root", "img"],
        &["search", "--root", "img", "foo"],
        &["status", "--root", "img"],
        &["history", "--root", "img"],
        &["boot", "list"],
        &["image", "lock", "--root", "img"],
    ] {
        assert!(parse_cmd(args).is_read_only(), "{args:?}");
    }
    for args in [
        &["install", "--root", "img", "pkg"][..],
        &["upgrade", "--root", "img"],
        &["apply", "--root", "img", "plan.json"],
        &["image", "lock", "--root", "img", "--export", "out"],
        &["publisher", "mirror", "rank", "--root", "img"],
        &["tree", "build"],
        &["tree", "bump", "apps/foo"],
    ] {
        assert!(!parse_cmd(args).is_read_only(), "{args:?}");
    }
}

#[test]
fn tree_subcommands_parse_and_check_is_read_only() {
    for args in [
        &["tree", "check"][..],
        &[
            "tree",
            "check",
            "--distfiles",
            "--config",
            "repo.kdl",
            "--cache",
            "/tmp/c",
        ],
        &["tree", "lint"],
        &["tree", "bump", "apps/foo", "library/bar"],
        &["tree", "update-pins"],
        &["tree", "update-pins", "recipes/apps/foo"],
        &[
            "tree",
            "try",
            "--upstream",
            "canopa=../canopa/.cache",
            "apps/foo",
        ],
        &[
            "tree",
            "build",
            "-j",
            "4",
            "--build-jobs",
            "2",
            "--keep-going",
            "--check-reproducible",
            "--key",
            "k.der",
            "apps/foo",
        ],
        &["tree", "build", "--jobs", "8"],
        &["tree", "mint-track", "--key", "k.der", "2027"],
        &[
            "tree",
            "resign",
            "--key",
            "k.der",
            "--source-repo",
            "upstream/repo",
        ],
        &["tree", "image", "--root", "img", "apps/foo"],
    ] {
        assert!(parse(args).is_ok(), "{args:?}: {:?}", parse(args));
    }
    for args in [&["tree", "check"][..], &["tree", "lint"]] {
        let cmd = Cli::try_parse_from(std::iter::once("cps").chain(args.iter().copied()))
            .unwrap()
            .command;
        assert!(cmd.is_read_only(), "{args:?}");
    }
    for bad in [
        &["tree", "build", "--jobs", "0"][..],
        &["tree", "build", "--jobs", "1025"],
        &["tree", "build", "--build-jobs", "0"],
    ] {
        assert!(parse(bad).is_err(), "accepted invalid {bad:?}");
    }
}
