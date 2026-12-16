use super::repo::MirrorAuthArgs;
use super::{Canceled, args::parse_repository, output::confirm};
use super::{Exit, args::Image, args::Target, output::print_json};
use crate::image::publishers::{MirrorSource, PublisherTarget, TrackSwitch};
use crate::model::Track;
use crate::system::{self, System};
use crate::{
    add_publisher_from_url, add_publisher_with_build_trust, audit_publisher_builds,
    list_publishers, prefer_publisher, release, remove_publisher, set_publisher_build_trust,
    set_publisher_repositories, set_publisher_track, set_publisher_track_from_url,
};
use anyhow::{Context, Result, bail, ensure};
use clap::Subcommand;
use std::io::{IsTerminal, Write};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

#[derive(Subcommand)]
pub(super) enum PublisherCommand {
    /// Show configured publishers in search order
    List {
        #[command(flatten)]
        image: Image,
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
    },
    /// Verify and append a publisher to the image's search order
    Add {
        #[command(flatten)]
        target: Target,
        /// Existing local repository
        #[arg(long, conflicts_with = "url", requires = "trust_root")]
        repo: Option<PathBuf>,
        /// Base URL of a TUF mirror containing metadata/ and targets/
        #[arg(long, requires_all = ["tuf_root", "trust_root"])]
        url: Option<String>,
        /// Trusted TUF root metadata for a mirror
        #[arg(long, conflicts_with = "repo")]
        tuf_root: Option<PathBuf>,
        /// Cache directory for a URL mirror
        #[arg(long, conflicts_with = "repo")]
        cache: Option<PathBuf>,
        /// Pinned CPS publisher trust root for --repo or --url
        #[arg(long)]
        trust_root: Option<PathBuf>,
        /// Require builder signatures from this KDL policy
        #[arg(long)]
        build_trust: Option<PathBuf>,
        /// The release track to follow
        #[arg(long, default_value = "rolling")]
        track: Track,
        /// With an HTTPS mirror URL: require exactly these root key SHA-256
        /// fingerprints instead of asking (repeat for each root key)
        #[arg(long, value_name = "SHA256", conflicts_with_all = ["repo", "url"])]
        expect_root_key: Vec<String>,
        #[command(flatten)]
        auth: MirrorAuthArgs,
        /// Publisher name with --repo or --url, or an HTTPS mirror URL
        #[arg(value_name = "NAME_OR_URL")]
        name: String,
    },
    /// Replace one or more local repository paths as a single change
    SetRepository {
        #[command(flatten)]
        target: Target,
        #[arg(long, required = true, value_name = "PUBLISHER=PATH", value_parser = parse_repository)]
        repo: Vec<(String, PathBuf)>,
    },
    /// Follow another release track of a publisher
    #[command(after_help = SET_TRACK_EXAMPLES)]
    SetTrack {
        #[command(flatten)]
        target: Target,
        /// A local repository or synchronized mirror cache of the track
        #[arg(long, conflicts_with = "url", required_unless_present = "url")]
        repo: Option<PathBuf>,
        /// Base URL of the track's TUF mirror
        #[arg(long, requires = "tuf_root")]
        url: Option<String>,
        /// Trusted TUF root metadata for --url
        #[arg(long, requires = "url")]
        tuf_root: Option<PathBuf>,
        /// Cache directory for --url (default: the publisher's cache with the track appended)
        #[arg(long, requires = "url")]
        cache: Option<PathBuf>,
        /// Switch even when the track offers older versions of installed packages
        #[arg(long)]
        allow_downgrade: bool,
        /// Report the downgrades without changing the image
        #[arg(long)]
        dry_run: bool,
        /// Print the downgrades as JSON
        #[arg(long)]
        json: bool,
        name: String,
        track: Track,
    },
    /// Show and rank the mirrors each publisher is fetched from
    Mirror {
        #[command(subcommand)]
        command: MirrorCommand,
    },
    /// Replace a publisher's locally configured builder keys and threshold
    SetBuildTrust {
        #[command(flatten)]
        target: Target,
        #[arg(long)]
        policy: PathBuf,
        /// Change admission policy without auditing existing packages
        #[arg(long)]
        future_only: bool,
        name: String,
    },
    /// Check installed packages against the configured builder policy
    AuditBuilds {
        #[command(flatten)]
        image: Image,
        name: String,
    },
    /// Search this publisher first when selecting new packages
    Prefer {
        #[command(flatten)]
        target: Target,
        name: String,
    },
    /// Remove a publisher that has no installed packages
    Remove {
        #[command(flatten)]
        target: Target,
        name: String,
    },
}

#[derive(Subcommand)]
pub(super) enum MirrorCommand {
    /// Show each publisher's mirrors in the order the next operation tries them
    #[command(after_help = MIRROR_LIST_EXAMPLES)]
    List {
        #[command(flatten)]
        image: Image,
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
        /// Publishers to show (default: every publisher fetched from mirrors)
        names: Vec<String>,
    },
    /// Probe every mirror's signed timestamp and order mirrors by freshness and speed
    #[command(after_help = MIRROR_RANK_EXAMPLES)]
    Rank {
        #[command(flatten)]
        image: Image,
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
        /// Publishers to rank (default: every publisher fetched from mirrors)
        names: Vec<String>,
    },
}

const SET_TRACK_EXAMPLES: &str = "Examples:
  sudo cps publisher set-track --dry-run --url https://packages.example.org/canopa-2029/ \\
      --tuf-root /etc/cps/keys/canopa-2029-root.json canopa 2029
  cps publisher set-track --root image --repo /srv/cps/canopa canopa rolling

The next upgrade moves installed packages to the new track. A track that offers
an older version of an installed package usually lacks its fix, so set-track
lists those packages and stops unless --allow-downgrade is given.";

const MIRROR_LIST_EXAMPLES: &str = "Examples:
  sudo cps publisher mirror list
  sudo cps publisher mirror list canopa --json

Mirrors from /etc/cps/mirrors/NAME.kdl come first, then the configured
source and the publisher's signed mirror list, in ranked order. The mirror
state is private to the account that syncs the image, usually root.";

const MIRROR_RANK_EXAMPLES: &str = "Examples:
  sudo cps publisher mirror rank
  sudo cps publisher mirror rank canopa

Enable cps-mirror-rank.timer to rank weekly. The next operation tries
mirrors in the ranked order; mirrors from /etc/cps/mirrors/NAME.kdl stay first.";

pub(super) fn run(command: PublisherCommand) -> Result<Exit> {
    match command {
        PublisherCommand::List { image, json } => {
            let publishers = list_publishers(&image.root)?;
            if json {
                print_json(&publishers)?;
            } else {
                let mut out = io::stdout().lock();
                writeln!(out, "PUBLISHER\tTRACK\tREPOSITORY")?;
                for publisher in publishers {
                    writeln!(
                        out,
                        "{}\t{}\t{}",
                        publisher.name,
                        publisher.track,
                        publisher.repository.display()
                    )?;
                }
            }
        }
        PublisherCommand::Add {
            target,
            repo,
            url,
            tuf_root,
            cache,
            trust_root,
            build_trust,
            track,
            expect_root_key,
            auth,
            name,
        } => {
            let auth = auth.resolve()?;
            let credentials;
            let (name, url, tuf_root, trust_root) = if repo.is_none() && url.is_none() {
                ensure!(
                    trust_root.is_none(),
                    "use --repo or --url with --trust-root"
                );
                ensure!(
                    name.contains("://"),
                    "provide an HTTPS mirror URL, or a publisher name with --repo or --url"
                );
                ensure!(
                    !expect_root_key.is_empty() || io::stdin().is_terminal(),
                    "publisher confirmation requires a terminal; use --expect-root-key, or --url with explicit trust files, for non-interactive setup"
                );
                let trusted_root = tuf_root
                    .as_deref()
                    .unwrap_or(Path::new("/etc/cps/tuf-root.json"));
                let bootstrap = release::PublisherBootstrap::fetch_with_auth(
                    &name,
                    trusted_root,
                    auth.as_ref(),
                )?;
                eprintln!("Publisher trust root verified by TUF.");
                eprintln!("Mirror: {}", bootstrap.url);
                eprintln!("TUF root SHA-256: {}", bootstrap.tuf_root_fingerprint());
                eprint!("{}", bootstrap.describe()?);
                if expect_root_key.is_empty() {
                    if !confirm(false, "Trust this publisher?")? {
                        return Err(Canceled.into());
                    }
                } else {
                    bootstrap.check_root_keys(&expect_root_key)?;
                }

                credentials = tempfile::tempdir()?;
                let root_path = credentials.path().join("root.json");
                let key_path = credentials.path().join("trust-root.json");
                fs::write(&root_path, &bootstrap.tuf_root)?;
                fs::write(&key_path, &bootstrap.trust_root)?;
                (
                    bootstrap.name,
                    Some(bootstrap.url.into()),
                    Some(root_path),
                    Some(key_path),
                )
            } else {
                (name, url, tuf_root, trust_root)
            };
            let trust_root = trust_root.context("missing trust root")?;
            if let Some(url) = url {
                let tuf_root = tuf_root.context("missing trusted TUF root")?;
                let cache = match (&target.root, cache) {
                    (Some(root), Some(cache)) => add_publisher_from_url(
                        root,
                        &name,
                        &MirrorSource {
                            url: &url,
                            tuf_root: &tuf_root,
                            cache: &cache,
                            auth: auth.as_ref(),
                        },
                        &trust_root,
                        &track,
                        build_trust.as_deref(),
                    )?,
                    (Some(_), None) => bail!("use --cache with an offline image"),
                    (None, cache) => {
                        let system = System::load(&target.config)?;
                        let held = system.lock()?;
                        let cache = match cache {
                            Some(cache) => cache,
                            None => system.publisher_cache(&name)?,
                        };
                        add_publisher_from_url(
                            &system.running(&held),
                            &name,
                            &MirrorSource {
                                url: &url,
                                tuf_root: &tuf_root,
                                cache: &cache,
                                auth: auth.as_ref(),
                            },
                            &trust_root,
                            &track,
                            build_trust.as_deref(),
                        )?
                    }
                };
                println!("Added {name} from {url} (cache {})", cache.display());
            } else {
                let repo = repo.context("missing local repository")?;
                edit_publishers(&target, |image| {
                    add_publisher_with_build_trust(
                        image,
                        &name,
                        &repo,
                        &trust_root,
                        &track,
                        build_trust.as_deref(),
                    )
                })?;
            }
        }
        PublisherCommand::SetRepository { target, repo } => {
            edit_publishers(&target, |image| set_publisher_repositories(image, &repo))?;
        }
        PublisherCommand::SetTrack {
            target,
            repo,
            url,
            tuf_root,
            cache,
            allow_downgrade,
            dry_run,
            json,
            name,
            track,
        } => {
            let downgrades = match (repo, url) {
                (Some(repo), _) => {
                    let switch = TrackSwitch {
                        name: &name,
                        track: &track,
                        repo: &repo,
                        allow_downgrade,
                        dry_run,
                    };
                    edit_publishers(&target, |image| set_publisher_track(image, &switch))?
                }
                (None, Some(url)) => {
                    let tuf_root = tuf_root.context("missing trusted TUF root")?;
                    let switch = |image: &dyn PublisherTarget, cache: &Path| {
                        let switch = TrackSwitch {
                            name: &name,
                            track: &track,
                            repo: cache,
                            allow_downgrade,
                            dry_run,
                        };
                        set_publisher_track_from_url(image, &switch, &url, &tuf_root)
                    };
                    let (cache, downgrades) = match (&target.root, cache) {
                        (Some(root), Some(cache)) => switch(root, &cache)?,
                        (Some(_), None) => bail!("use --cache with an offline image"),
                        (None, cache) => {
                            let system = System::load(&target.config)?;
                            let held = system.lock()?;
                            let cache = match cache {
                                Some(cache) => cache,
                                None => system.publisher_cache(&format!("{name}-{track}"))?,
                            };
                            switch(&system.running(&held), &cache)?
                        }
                    };
                    if !dry_run {
                        eprintln!("Synchronized track {track} into {}", cache.display());
                    }
                    downgrades
                }
                (None, None) => bail!("use --repo or --url"),
            };
            if json {
                print_json(&downgrades)?;
            } else {
                let mut out = io::stdout().lock();
                for downgrade in &downgrades {
                    writeln!(out, "Downgrade {downgrade}")?;
                }
                if !dry_run {
                    writeln!(
                        out,
                        "{name} now follows track {track}; run cps upgrade to move installed packages"
                    )?;
                }
            }
        }
        PublisherCommand::Mirror { command } => {
            let (report, json) = match command {
                MirrorCommand::List { image, json, names } => {
                    (release::list_publisher_mirrors(&image.root, &names)?, json)
                }
                MirrorCommand::Rank { image, json, names } => {
                    (release::rank_publisher_mirrors(&image.root, &names)?, json)
                }
            };
            if json {
                print_json(&report)?;
            } else if report.is_empty() {
                writeln!(
                    io::stdout().lock(),
                    "No publisher is fetched from TUF mirrors."
                )?;
            } else {
                let mut out = io::stdout().lock();
                for (index, publisher) in report.iter().enumerate() {
                    if index > 0 {
                        writeln!(out)?;
                    }
                    write!(out, "{publisher}")?;
                }
            }
            let failed = report
                .iter()
                .filter(|publisher| publisher.error.is_some())
                .map(|publisher| publisher.publisher.as_str())
                .collect::<Vec<_>>();
            ensure!(
                failed.is_empty(),
                "could not rank the mirrors of {}",
                failed.join(", ")
            );
        }
        PublisherCommand::SetBuildTrust {
            target,
            policy,
            future_only,
            name,
        } => {
            edit_publishers(&target, |image| {
                set_publisher_build_trust(image, &name, &policy, future_only)
            })?;
            if future_only {
                println!("Configured build trust for future packages from {name}");
            } else {
                println!("Configured build trust for {name}");
            }
        }
        PublisherCommand::AuditBuilds { image, name } => {
            let audit = audit_publisher_builds(&image.root, &name)?;
            for finding in &audit.failures {
                eprintln!("{finding}");
            }
            println!(
                "Verified build evidence for {} installed package(s) from {name}",
                audit.verified
            );
            if !audit.failures.is_empty() {
                eprintln!(
                    "cps: {} installed package(s) failed build audit",
                    audit.failures.len()
                );
                return Ok(Exit::Found);
            }
        }
        PublisherCommand::Prefer { target, name } => {
            edit_publishers(&target, |image| prefer_publisher(image, &name))?;
        }
        PublisherCommand::Remove { target, name } => {
            edit_publishers(&target, |image| remove_publisher(image, &name))?;
        }
    }
    Ok(Exit::Ok)
}

/// Run a publisher edit on the offline image `--root` names, or on the
/// running system with its environments lock held.
fn edit_publishers<T>(
    target: &Target,
    edit: impl FnOnce(&dyn PublisherTarget) -> Result<T>,
) -> Result<T> {
    match &target.root {
        Some(root) => edit(root),
        None => {
            let system = System::load(&target.config)?;
            let held = system.lock()?;
            edit(&system.running(&held))
        }
    }
}

/// Remove the publisher a Git install registered when the install does not
/// go ahead.
pub(super) fn forget_git_publisher(
    system: &System,
    held: &system::EnvironmentsLock,
    name: Option<&str>,
) {
    if let Some(name) = name
        && let Err(error) = remove_publisher(&system.running(held), name)
    {
        eprintln!("Warning: could not remove the Git publisher {name}: {error:#}");
    }
}
