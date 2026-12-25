use super::{
    Canceled, Exit, args::Target, output::confirm, output::print_package_changes,
    publisher::forget_git_publisher,
};
use crate::kdl_format::{UnattendedMode, UnattendedReboot, UnattendedUpgradeConfig};
use crate::plan::ReleaseEligibility;
use crate::system::{self, System, UpdateStatus};
use crate::{
    GitSnapshotRef, MarkChoice, PhasedUpdateDeferred, Plan, PlanOptions, Request, apply,
    fetch_plan_with_archives, release,
};
use anyhow::{Context, Result, ensure};
use clap::{Args, Subcommand};
use std::io::{IsTerminal, Write};
use std::{
    fs::File,
    io,
    path::{Path, PathBuf},
};

/// Options of every command that plans a transaction and asks to apply it.
#[derive(Args)]
pub(super) struct PlanArgs {
    #[command(flatten)]
    target: Target,
    /// Confirm the displayed transaction without prompting
    #[arg(short = 'y', long, conflicts_with = "dry_run")]
    yes: bool,
    /// Preview the transaction without applying it
    #[arg(short = 'n', long)]
    pub(super) dry_run: bool,
    /// Save the exact transaction plan, for `cps status --plan` or a later `cps apply`
    #[arg(long, value_name = "PLAN")]
    pub(super) save_plan: Option<PathBuf>,
}

/// The options of a command that changes packages or what they install.
#[derive(Args)]
pub(super) struct ChangeOptions {
    #[command(flatten)]
    pub(super) plan: PlanArgs,
    /// Skip recommended packages when resolving the transaction
    #[arg(long)]
    no_recommends: bool,
    /// Stage the change in a new Btrfs trial boot environment, or for repair and revert a
    /// verified recovery root, instead of changing the running root
    #[arg(long, conflicts_with = "root")]
    stage: bool,
    /// Set by install and upgrade, the only changes that refresh catalogs
    #[arg(skip)]
    no_refresh: bool,
}

impl From<PlanArgs> for ChangeOptions {
    fn from(plan: PlanArgs) -> Self {
        Self {
            plan,
            no_recommends: false,
            stage: false,
            no_refresh: false,
        }
    }
}

const INSTALL_EXAMPLES: &str = "\
Examples:
  cps install apps/htop                    Install on the running system
  cps install -n apps/htop                 Preview the transaction only
  cps install --build-deps apps/htop       Install the package's build dependencies
  cps install --root image -y apps/htop    Install into an offline image
  cps install --root image -n --save-plan plan.json apps/htop
                                           Save the plan for cps fetch and cps apply
  cps install --git https://example.org/tool.git --track-branch main";

const UPGRADE_EXAMPLES: &str = "\
Examples:
  cps upgrade --check                      Report available upgrades and blockers
  cps upgrade                              Upgrade the running system
  cps upgrade --live-only                  Apply only updates that do not require a reboot
  cps upgrade --fetch-only                 Download verified upgrade payloads without applying
  cps upgrade --unattended                 Apply live updates and auto-stage any reboot upgrade
  cps upgrade --unattended --no-stage      Apply live updates and only pre-fetch staged payloads
  cps upgrade --stage                      Stage the upgrade in a trial boot environment
  cps upgrade --root image -y              Upgrade an offline image";

#[derive(Clone, Copy, clap::ValueEnum)]
pub(super) enum GitSignedArg {
    /// The installed commit itself
    Commit,
    /// An annotated tag that points at the installed commit
    Tag,
}

#[derive(Subcommand)]
pub(super) enum ChangeCommand {
    /// Install packages
    #[command(after_help = INSTALL_EXAMPLES)]
    Install {
        #[command(flatten)]
        change: ChangeOptions,
        /// Use the currently cached catalogs
        #[arg(long, conflicts_with = "root")]
        no_refresh: bool,
        /// Reconcile the image to exactly these packages and their dependencies
        #[arg(long, conflicts_with_all = ["profile", "lock", "git"])]
        exact: bool,
        /// Install the build dependencies from each package's verified archived recipe
        #[arg(long, conflicts_with_all = ["exact", "profile", "lock", "git"])]
        build_deps: bool,
        /// Install the configured signed release profile into an image with no packages
        #[arg(
            long,
            requires = "root",
            conflicts_with_all = ["packages", "lock", "git"],
            help_heading = "Image provisioning"
        )]
        profile: bool,
        /// Install the exact composition of this image lock into a newly created image
        #[arg(
            long,
            value_name = "LOCK",
            requires = "root",
            conflicts_with_all = ["packages", "git"],
            help_heading = "Image provisioning"
        )]
        lock: Option<PathBuf>,
        /// Build and install the package described by cps.kdl in this Git repository
        #[arg(
            long,
            value_name = "URL",
            requires = "git_ref",
            conflicts_with_all = ["packages", "root"],
            help_heading = "Git source"
        )]
        git: Option<String>,
        /// Pin the Git install to a full commit ID
        #[arg(long, requires = "git", group = "git_ref", help_heading = "Git source")]
        commit: Option<String>,
        /// Follow this branch when running cps upgrade
        #[arg(long, requires = "git", group = "git_ref", help_heading = "Git source")]
        track_branch: Option<String>,
        /// Require Git signatures from the signers in ssh:PATH or openpgp:PATH
        #[arg(
            long,
            requires = "git",
            value_name = "FORMAT:PATH",
            help_heading = "Git source"
        )]
        allowed_signers: Option<String>,
        /// Which Git object must carry the allowed signature
        #[arg(
            long,
            requires = "allowed_signers",
            value_enum,
            default_value = "commit",
            help_heading = "Git source"
        )]
        require_signed: GitSignedArg,
        /// Packages to install, optionally with a publisher and version
        #[arg(
            required_unless_present_any = ["git", "profile", "lock"],
            value_name = "PACKAGE"
        )]
        packages: Vec<String>,
    },
    /// Remove installed packages
    Remove {
        #[command(flatten)]
        change: ChangeOptions,
        #[arg(required = true, value_name = "PACKAGE")]
        packages: Vec<String>,
    },
    /// Remove dependencies no longer needed by explicitly installed packages
    Autoremove {
        #[command(flatten)]
        change: ChangeOptions,
    },
    /// Upgrade the installed packages, or report available upgrades with --check
    #[command(after_help = UPGRADE_EXAMPLES)]
    Upgrade {
        #[command(flatten)]
        change: ChangeOptions,
        /// Use the currently cached catalogs
        #[arg(long, conflicts_with = "root")]
        no_refresh: bool,
        /// Report upgrades, blockers, and any reboot requirement without changing anything
        #[arg(
            long,
            conflicts_with_all = ["root", "yes", "dry_run", "save_plan", "stage", "no_recommends"]
        )]
        check: bool,
        /// With --check, probe the exact newer version of this held-back package
        #[arg(long, value_name = "PACKAGE", requires = "check")]
        explain: Option<String>,
        /// With --check, report the result as JSON
        #[arg(long, requires = "check")]
        json: bool,
        /// Upgrade even if this image is outside the signed profile rollout
        #[arg(long, conflicts_with = "check")]
        force_rollout: bool,
        /// Use only the distribution publishers
        #[arg(long, conflicts_with = "root")]
        base_only: bool,
        /// Upgrade only packages that can apply live without staging a reboot
        #[arg(long, conflicts_with_all = ["root", "stage", "unattended"])]
        live_only: bool,
        /// Plan the upgrade and download verified payloads without applying or staging
        #[arg(long, conflicts_with_all = ["check", "dry_run", "yes", "stage", "unattended"])]
        fetch_only: bool,
        /// Run unattended upgrades per image.kdl (default: apply live updates and auto-stage reboots)
        #[arg(
            long,
            conflicts_with_all = ["root", "check", "stage", "yes", "save_plan", "live_only", "fetch_only"]
        )]
        unattended: bool,
        /// With --unattended, override stage mode to pre-fetch payloads without creating a trial
        #[arg(long, requires = "unattended")]
        no_stage: bool,
    },
    /// Restore damaged managed files
    Repair {
        #[command(flatten)]
        change: ChangeOptions,
        /// Repair only this managed path, absolute or relative to the image root (repeat for each path)
        #[arg(long = "path", value_name = "PATH", conflicts_with = "packages")]
        paths: Vec<String>,
        /// Repair the paths of these installed packages (default: every package)
        #[arg(value_name = "PACKAGE")]
        packages: Vec<String>,
    },
    /// Restore vendor defaults for preserved configuration files
    Revert {
        #[command(flatten)]
        change: ChangeOptions,
        /// Preserved configuration file to restore, absolute or relative to the image root
        #[arg(required = true, value_name = "PATH")]
        paths: Vec<String>,
    },
    /// Freeze installed or explicitly named versions until they are unfrozen
    Freeze {
        #[command(flatten)]
        change: ChangeOptions,
        /// Why the versions are frozen, shown by cps list --frozen
        #[arg(long)]
        reason: Option<String>,
        #[arg(required = true, value_name = "NAME[@VERSION]")]
        packages: Vec<String>,
    },
    /// Lift package version freezes
    Unfreeze {
        #[command(flatten)]
        change: ChangeOptions,
        #[arg(required = true, value_name = "NAME")]
        packages: Vec<String>,
    },
    /// Change local request marks without installing or removing packages
    Mark {
        #[command(flatten)]
        change: ChangeOptions,
        #[arg(value_enum)]
        choice: MarkChoice,
        #[arg(required = true, value_name = "PACKAGE")]
        packages: Vec<String>,
    },
}

pub(super) fn run(command: ChangeCommand) -> Result<Exit> {
    match command {
        ChangeCommand::Install {
            change: mut options,
            no_refresh,
            exact,
            build_deps,
            profile,
            lock,
            git,
            commit,
            track_branch,
            allowed_signers,
            require_signed,
            packages,
        } => {
            options.no_refresh = no_refresh;
            let signatures = allowed_signers
                .map(|signers| {
                    system::GitSignatures::new(
                        &signers,
                        match require_signed {
                            GitSignedArg::Commit => system::GitSignedObject::Commit,
                            GitSignedArg::Tag => system::GitSignedObject::Tag,
                        },
                    )
                })
                .transpose()?;
            let source = match (git.as_deref(), commit.as_deref(), track_branch.as_deref()) {
                (Some(url), Some(commit), None) => {
                    Some((url, GitSnapshotRef::Commit(commit), signatures))
                }
                (Some(url), None, Some(branch)) => {
                    Some((url, GitSnapshotRef::Branch(branch), signatures))
                }
                (None, None, None) => None,
                _ => unreachable!("clap validates Git install arguments"),
            };
            let request = if let Some(lock) = lock {
                Request::InstallLock {
                    lock: Box::new(crate::read_image_lock(&lock)?),
                }
            } else if profile {
                Request::InstallProfile
            } else if exact {
                Request::ExactInstall { packages }
            } else if build_deps {
                Request::InstallBuildDeps { packages }
            } else {
                Request::Install { packages }
            };
            change_with_flags(options, request, ChangeFlags::default(), source)?;
        }
        ChangeCommand::Upgrade {
            change: mut options,
            no_refresh,
            check,
            explain,
            json,
            force_rollout,
            base_only,
            live_only,
            fetch_only,
            unattended,
            no_stage,
        } => {
            options.no_refresh = no_refresh;
            if check {
                return check_system_updates(
                    &options.plan.target.config,
                    !no_refresh,
                    json,
                    base_only,
                    live_only,
                    explain.as_deref(),
                );
            }
            if unattended {
                unattended_upgrade(options, force_rollout, base_only, no_stage)?;
                return Ok(Exit::Ok);
            }
            change_with_flags(
                options,
                Request::Update,
                ChangeFlags {
                    force_rollout,
                    base_only,
                    live_only,
                    fetch_only,
                },
                None,
            )?;
        }
        ChangeCommand::Remove {
            change: options,
            packages,
        } => change(options, Request::Remove { packages })?,
        ChangeCommand::Autoremove { change: options } => change(options, Request::Autoremove)?,
        ChangeCommand::Repair {
            change: options,
            paths,
            packages,
        } => {
            let request = if paths.is_empty() {
                Request::Repair { packages }
            } else {
                Request::RepairPaths { paths }
            };
            change(options, request)?;
        }
        ChangeCommand::Revert {
            change: options,
            paths,
        } => change(options, Request::Revert { paths })?,
        ChangeCommand::Freeze {
            change: options,
            reason,
            packages,
        } => change(options, Request::Freeze { packages, reason })?,
        ChangeCommand::Unfreeze {
            change: options,
            packages,
        } => change(options, Request::Unfreeze { packages })?,
        ChangeCommand::Mark {
            change: options,
            choice,
            packages,
        } => change(options, Request::Mark { choice, packages })?,
    }
    Ok(Exit::Ok)
}

fn save(path: &Path, plan: &Plan) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer_pretty(&mut file, plan)?;
    writeln!(file)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    File::open(parent)?.sync_all()?;
    Ok(())
}

fn choose_install_source(package: &str, sources: &[crate::query::InstallSource]) -> Result<usize> {
    eprintln!("Choose a publisher for {package}");
    for (index, source) in sources.iter().enumerate() {
        eprintln!("  {}. {} ({})", index + 1, source.publisher, source.version);
    }
    loop {
        eprint!("Publisher [1] ");
        io::stderr().flush()?;
        let mut answer = String::new();
        ensure!(
            io::stdin().read_line(&mut answer)? != 0,
            "publisher selection canceled"
        );
        let answer = answer.trim();
        if answer.is_empty() {
            return Ok(0);
        }
        if let Ok(number) = answer.parse::<usize>()
            && (1..=sources.len()).contains(&number)
        {
            return Ok(number - 1);
        }
        eprintln!("Enter a number from 1 to {}.", sources.len());
    }
}

type GitSource<'a> = (&'a str, GitSnapshotRef<'a>, Option<system::GitSignatures>);

#[derive(Clone, Copy, Default)]
struct ChangeFlags {
    force_rollout: bool,
    base_only: bool,
    live_only: bool,
    fetch_only: bool,
}

/// Plan and apply a change on the running system, or on the image `--root` names.
pub(super) fn change(options: ChangeOptions, request: Request) -> Result<()> {
    change_with_flags(options, request, ChangeFlags::default(), None)
}

fn change_with_flags(
    options: ChangeOptions,
    request: Request,
    flags: ChangeFlags,
    git: Option<GitSource<'_>>,
) -> Result<()> {
    match &options.plan.target.root {
        Some(root) => change_image(root, &options, request, flags),
        None => change_system(options, request, flags, git),
    }
}

/// Plan a change for an offline image, then fetch its payloads and apply it.
fn change_image(
    root: &Path,
    options: &ChangeOptions,
    request: Request,
    flags: ChangeFlags,
) -> Result<()> {
    if matches!(request, Request::Update) {
        // An offline image never refreshes its catalogs here, so say how old
        // they are rather than let "Nothing to do." hide a stale cache.
        for (publisher, age) in release::cached_catalog_ages(root)? {
            match age {
                Some(age) => eprintln!(
                    "Using the cached catalog of {publisher}, refreshed {} hours ago",
                    age / 3600
                ),
                None => {
                    eprintln!("Using the cached catalog of {publisher}, with no recorded refresh")
                }
            }
        }
    }
    let plan = crate::plan::plan(
        root,
        request,
        PlanOptions {
            install_recommends: !options.no_recommends,
            force_phased_update: flags.force_rollout,
        },
    )?;
    if let Some(path) = &options.plan.save_plan {
        save(path, &plan).with_context(|| format!("saving {}", path.display()))?;
    }
    // As on the running system, a plan that changes nothing commits no revision.
    if !plan.changes_image() {
        println!("Nothing to do.");
        return Ok(());
    }
    println!("{}", plan.summary());
    if options.plan.dry_run {
        return Ok(());
    }
    if flags.fetch_only {
        let count = fetch_plan_with_archives(root, &plan, &[])?;
        if count == 0 {
            println!("Payloads are already cached.");
        } else {
            println!("Fetched {count} payload(s).");
        }
        return Ok(());
    }
    if !confirm(options.plan.yes, "Proceed?")? {
        return Err(Canceled.into());
    }
    fetch_plan_with_archives(root, &plan, &[])?;
    println!("Image revision {}", apply(root, &plan)?);
    Ok(())
}

fn change_system(
    options: ChangeOptions,
    mut request: Request,
    flags: ChangeFlags,
    git: Option<GitSource<'_>>,
) -> Result<()> {
    let recovery = request.is_recovery();
    let system = System::load(&options.plan.target.config)?
        .with_install_recommends(!options.no_recommends)
        .with_force_phased_update(flags.force_rollout)
        .with_base_only(flags.base_only)
        .with_live_only(flags.live_only);
    let held = system.lock()?;
    let refresh = !options.no_refresh;
    let mut git_preview = false;
    let mut approve_git = |change: &system::GitChange| -> Result<bool> {
        let branch = change
            .branch
            .as_ref()
            .map_or(String::new(), |branch| format!(" (tracking {branch})"));
        let revision = change.previous.as_ref().map_or_else(
            || change.commit.clone(),
            |previous| format!("{previous} → {}", change.commit),
        );
        println!(
            "Git {}{branch}\n  {}\n  {revision}",
            change.package, change.url
        );
        if let Some(signature) = &change.signature {
            println!("  {signature}");
        }
        if options.plan.dry_run {
            git_preview = true;
            return Ok(false);
        }
        confirm(options.plan.yes, "Build this Git commit?")
    };
    let mut added_publisher = None;
    if let Some((url, reference, signatures)) = git {
        let Some(install) =
            system.prepare_git_install(&held, url, reference, signatures, &mut approve_git)?
        else {
            return Ok(());
        };
        added_publisher = install.added_publisher;
        request = Request::Install {
            packages: vec![install.package],
        };
    }
    let added_publisher = added_publisher.as_deref();
    let git_updates = if refresh
        && !flags.base_only
        && !flags.live_only
        && !flags.fetch_only
        && matches!(request, Request::Update)
    {
        system.prepare_git_updates(approve_git)?
    } else {
        Vec::new()
    };
    let result = if !git_updates.is_empty() {
        system.plan_git_upgrade(&git_updates, refresh)
    } else if !options.plan.yes
        && !options.plan.dry_run
        && !flags.fetch_only
        && io::stdin().is_terminal()
    {
        system.plan_with_source_selection(request, refresh, choose_install_source)
    } else {
        system.plan(request, refresh)
    };
    let mut change = match result {
        Ok(change) => change,
        Err(error) => {
            forget_git_publisher(&system, &held, added_publisher);
            if let Some(deferred) = error.downcast_ref::<PhasedUpdateDeferred>() {
                println!("{deferred}");
                return Ok(());
            }
            return Err(error);
        }
    };
    if options.stage {
        change = change.with_staging();
    }
    if let (Request::ResolveConfig { path, .. }, Some(reason)) =
        (&change.saved_plan().request, change.boot_reason())
    {
        anyhow::bail!(
            "taking the vendor copy of {path} needs a new boot environment because {reason}; \
             prepare one with `cps revert /{path}`"
        );
    }
    if let Some(path) = &options.plan.save_plan {
        save(path, &change.to_saved())?;
    }
    if !change.saved_plan().deferred_publishers().is_empty() {
        eprintln!(
            "Deferred publishers: {}",
            change
                .saved_plan()
                .deferred_publishers()
                .iter()
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    if change.is_empty() {
        if !options.plan.dry_run
            && matches!(
                change.saved_plan().request,
                Request::Update | Request::UpdateProfile
            )
        {
            system::clear_prefetched_upgrade();
        }
        if !git_preview {
            println!("Nothing to do.");
        }
        return Ok(());
    }
    if !options.stage
        && !flags.fetch_only
        && change.boot_reason().is_some()
        && let Some(trial) = system.matching_auto_staged_trial(change.saved_plan())?
    {
        if !options.plan.dry_run {
            system::clear_prefetched_upgrade();
        }
        println!(
            "Upgrade is already staged in auto-staged trial {trial}. Reboot when ready to use the new system."
        );
        return Ok(());
    }
    // Recovery and settings changes are described by their plan summary.
    if recovery || change.packages().is_empty() {
        println!("{}", change.summary());
    } else {
        print_package_changes(change.packages());
    }
    for effect in change.service_effects() {
        println!("{effect}");
    }
    let prepare_recovery = recovery && change.boot_reason().is_some();
    if prepare_recovery {
        println!("CPS will prepare a verified recovery root for separate activation.");
    } else if let Some(reason) = change.boot_reason() {
        println!("A reboot will be required because {reason}.");
    } else {
        println!("Changes will take effect on the running system.");
    }
    if !flags.fetch_only
        && let Some(trial) = system.pending_auto_staged_trial()?
    {
        let verb = if options.plan.dry_run {
            "would"
        } else {
            "will"
        };
        let action = if change.boot_reason().is_some() {
            "replaced"
        } else {
            "discarded"
        };
        println!("Pending auto-staged trial {trial} {verb} be {action}.");
    }
    if options.plan.dry_run {
        return Ok(());
    }
    if flags.fetch_only {
        let already_staged = change.boot_reason().is_some()
            && system
                .matching_auto_staged_trial(change.saved_plan())?
                .is_some();
        match system.fetch(&held, &change) {
            Ok(count) => {
                if already_staged {
                    system::clear_prefetched_upgrade();
                } else {
                    system::record_prefetched_upgrade(&change);
                }
                if count == 0 {
                    println!("Payloads are already cached.");
                } else {
                    println!("Fetched {count} payload(s).");
                }
            }
            Err(error) if error.downcast_ref::<system::RetryBaseOnly>().is_some() => {
                eprintln!("Warning: {error:#}. Replanning with distribution publishers only.");
                drop(held);
                return change_system(
                    options,
                    Request::Update,
                    ChangeFlags {
                        base_only: true,
                        ..flags
                    },
                    None,
                );
            }
            Err(error) => return Err(error),
        }
        return Ok(());
    }
    // Other CPS commands may run while the prompt waits. Apply checks that
    // the plan is still current once the lock is held again.
    drop(held);
    if !confirm(options.plan.yes, "Proceed?")? {
        if added_publisher.is_some() {
            forget_git_publisher(&system, &system.lock()?, added_publisher);
        }
        return Err(Canceled.into());
    }
    let held = system.lock()?;
    if prepare_recovery {
        let root = system.prepare_recovery(&held, &change)?;
        println!("Prepared recovery root {}", root.display());
    } else {
        match system.apply(&held, &change) {
            Ok(id) => print_applied(id.as_deref(), change.saved_plan()),
            Err(error) if error.downcast_ref::<system::RetryBaseOnly>().is_some() => {
                eprintln!("Warning: {error:#}. Replanning with distribution publishers only.");
                drop(held);
                return change_system(
                    options,
                    Request::Update,
                    ChangeFlags {
                        base_only: true,
                        ..flags
                    },
                    None,
                );
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Report an applied change, and the configuration updates it leaves to review.
pub(super) fn print_applied(staged: Option<&str>, plan: &Plan) {
    match staged {
        Some(id) => println!("Prepared {id}. Reboot when ready to use the new system."),
        None => println!("Changes are available now."),
    }
    print_config_updates(plan, staged.is_some());
}

fn print_config_updates(plan: &Plan, staged: bool) {
    let updates = match plan.staged_config_updates() {
        0 => return,
        1 => "1 configuration update".to_owned(),
        count => format!("{count} configuration updates"),
    };
    let when = if staged {
        "After rebooting, review"
    } else {
        "Review"
    };
    println!("{when} {updates} with `cps config list`; your local files were kept.");
}

enum LivePassOutcome {
    Done,
    RetryBaseOnly(anyhow::Error),
    Applied(bool),
}

enum StagedPassOutcome {
    None,
    TrialReady,
}

/// Run an unattended upgrade following the `unattended-upgrade` policy in
/// `image.kdl`, with explicit CLI flags overriding config defaults.
fn unattended_upgrade(
    mut options: ChangeOptions,
    force_rollout: bool,
    base_only: bool,
    no_stage: bool,
) -> Result<()> {
    let loaded = System::load(&options.plan.target.config)?;
    let policy = loaded.unattended_upgrade().clone();
    let effective_base_only = base_only || policy.base_only;
    let mode = if no_stage && policy.mode == UnattendedMode::Stage {
        UnattendedMode::LiveAndFetch
    } else {
        policy.mode
    };
    let reboot_policy = if mode == UnattendedMode::Stage {
        policy.reboot
    } else {
        UnattendedReboot::Never
    };

    if policy.only_on_ac_power && !system::on_ac_power()? {
        println!(
            "Skipping unattended upgrade: system is on battery power (only-on-ac-power is enabled)."
        );
        return Ok(());
    }

    let mut system = loaded
        .with_install_recommends(!options.no_recommends)
        .with_force_phased_update(force_rollout)
        .with_base_only(effective_base_only)
        .with_excluded_packages(policy.exclude.clone());
    let held = system.lock()?;
    if let Some(reason) = system.pending_boot_switch()? {
        println!("Skipping unattended upgrade: {reason}.");
        if !options.plan.dry_run {
            system::disarm_restage();
        }
        return Ok(());
    }

    let deferred = system.refresh_for_upgrade(!options.no_refresh)?;
    if !deferred.is_empty() {
        eprintln!(
            "Deferred publishers: {}",
            deferred.iter().cloned().collect::<Vec<_>>().join(", ")
        );
    }

    if policy.advisories_only {
        let advisories = system.matching_advisories()?;
        if advisories.is_empty() {
            println!("Skipping unattended upgrade: no matching signed release advisories.");
            if !options.plan.dry_run {
                system::disarm_restage();
            }
            return Ok(());
        }
        let ids: Vec<_> = advisories.iter().map(|a| a.id.as_str()).collect();
        println!("Matching release advisories: {}", ids.join(", "));
    }

    if mode == UnattendedMode::FetchOnly {
        return unattended_fetch_only(&mut system, &held, &options);
    }

    let mut had_live = match unattended_live_pass(&mut system, &held, &options)? {
        LivePassOutcome::Done => return Ok(()),
        LivePassOutcome::RetryBaseOnly(error) => {
            eprintln!("Warning: {error:#}. Replanning with distribution publishers only.");
            drop(held);
            options.no_refresh = true;
            return unattended_upgrade(options, force_rollout, true, no_stage);
        }
        LivePassOutcome::Applied(applied) => applied,
    };

    if policy.autoremove {
        had_live |= unattended_autoremove_pass(&mut system, &held, &options)?;
    }

    if mode == UnattendedMode::LiveOnly {
        if !options.plan.dry_run {
            system::disarm_restage();
            system::clear_prefetched_upgrade();
        }
        if !had_live {
            println!("Nothing to do.");
        }
        return Ok(());
    }

    let stage = mode == UnattendedMode::Stage;
    let outcome = unattended_staged_pass(&mut system, &held, &options, had_live, stage)?;
    if matches!(outcome, StagedPassOutcome::TrialReady) && reboot_policy != UnattendedReboot::Never
    {
        maybe_trigger_unattended_reboot(
            &system,
            &held,
            &policy,
            reboot_policy,
            options.plan.dry_run,
        )?;
    }
    Ok(())
}

fn unattended_fetch_only(
    system: &mut System,
    held: &system::EnvironmentsLock,
    options: &ChangeOptions,
) -> Result<()> {
    let change = match system.plan(Request::Update, false) {
        Ok(change) => change,
        Err(error) => {
            if let Some(deferred) = error.downcast_ref::<PhasedUpdateDeferred>() {
                println!("{deferred}");
                if !options.plan.dry_run {
                    system::disarm_restage();
                }
                return Ok(());
            }
            return Err(error);
        }
    };
    if change.is_empty() {
        if !options.plan.dry_run {
            system::disarm_restage();
            system::clear_prefetched_upgrade();
        }
        println!("Nothing to do.");
        return Ok(());
    }
    if change.boot_reason().is_some()
        && let Some(trial) = system.matching_auto_staged_trial(change.saved_plan())?
    {
        if !options.plan.dry_run {
            system::disarm_restage();
            system::clear_prefetched_upgrade();
        }
        println!(
            "Auto-staged trial {trial} is already up to date. Reboot when ready to use the new system."
        );
        return Ok(());
    }
    if options.plan.dry_run {
        if change.packages().is_empty() {
            println!("{}", change.summary());
        } else {
            print_package_changes(change.packages());
        }
        println!("Upgrade payloads would be fetched without applying or staging.");
        return Ok(());
    }
    let (fetched, fetched_change) = match system.fetch(held, &change) {
        Ok(count) => (count, change),
        Err(error) if error.downcast_ref::<system::RetryBaseOnly>().is_some() => {
            eprintln!(
                "Warning: {error:#}. Fetching upgrade payloads with distribution publishers only."
            );
            system.set_base_only(true);
            let base_change = system.plan(Request::Update, false)?;
            if base_change.is_empty() {
                system::disarm_restage();
                system::clear_prefetched_upgrade();
                println!("Nothing to do.");
                return Ok(());
            }
            if base_change.boot_reason().is_some()
                && let Some(trial) = system.matching_auto_staged_trial(base_change.saved_plan())?
            {
                system::disarm_restage();
                system::clear_prefetched_upgrade();
                println!(
                    "Auto-staged trial {trial} is already up to date. Reboot when ready to use the new system."
                );
                return Ok(());
            }
            let count = system.fetch(held, &base_change)?;
            (count, base_change)
        }
        Err(error) => return Err(error),
    };
    system::disarm_restage();
    system::record_prefetched_upgrade(&fetched_change);
    if fetched == 0 {
        println!("Upgrade payloads are already cached.");
    } else {
        println!("Fetched {fetched} payload(s).");
    }
    Ok(())
}

fn unattended_live_pass(
    system: &mut System,
    held: &system::EnvironmentsLock,
    options: &ChangeOptions,
) -> Result<LivePassOutcome> {
    system.set_live_only(true);
    let live_change = match system.plan(Request::Update, false) {
        Ok(change) => change,
        Err(error) => {
            if let Some(deferred) = error.downcast_ref::<PhasedUpdateDeferred>() {
                println!("{deferred}");
                if !options.plan.dry_run {
                    system::disarm_restage();
                }
                return Ok(LivePassOutcome::Done);
            }
            return Err(error);
        }
    };
    if live_change.is_empty() {
        return Ok(LivePassOutcome::Applied(false));
    }
    if live_change.packages().is_empty() {
        println!("{}", live_change.summary());
    } else {
        print_package_changes(live_change.packages());
    }
    for effect in live_change.service_effects() {
        println!("{effect}");
    }
    if options.plan.dry_run {
        if let Some(trial) = system.pending_auto_staged_trial()? {
            println!("Pending auto-staged trial {trial} would be discarded.");
        }
        println!("Live changes would take effect on the running system.");
        return Ok(LivePassOutcome::Applied(true));
    }
    let live_options = system::ApplyOptions {
        auto_staged: false,
        restage_on_discard: false,
    };
    match system.apply_with_options(held, &live_change, live_options) {
        Ok(None) => {
            println!("Live changes are available now.");
            print_config_updates(live_change.saved_plan(), false);
            Ok(LivePassOutcome::Applied(true))
        }
        Ok(Some(id)) => {
            println!("Prepared {id}. Reboot when ready to use the new system.");
            Ok(LivePassOutcome::Done)
        }
        Err(error) if error.downcast_ref::<system::RetryBaseOnly>().is_some() => {
            Ok(LivePassOutcome::RetryBaseOnly(error))
        }
        Err(error) => Err(error),
    }
}

fn unattended_autoremove_pass(
    system: &mut System,
    held: &system::EnvironmentsLock,
    options: &ChangeOptions,
) -> Result<bool> {
    system.set_live_only(false);
    let cleanup = system.plan(Request::Autoremove, false)?;
    if cleanup.is_empty() {
        return Ok(false);
    }
    if let Some(reason) = cleanup.boot_reason() {
        println!("Skipping unattended autoremove: reboot required because {reason}.");
        return Ok(false);
    }
    if cleanup.packages().is_empty() {
        println!("{}", cleanup.summary());
    } else {
        print_package_changes(cleanup.packages());
    }
    for effect in cleanup.service_effects() {
        println!("{effect}");
    }
    if options.plan.dry_run {
        println!("Unused automatic packages would be removed on the running system.");
        return Ok(true);
    }
    let live_options = system::ApplyOptions {
        auto_staged: false,
        restage_on_discard: false,
    };
    system.apply_with_options(held, &cleanup, live_options)?;
    println!("Removed unused automatic packages.");
    Ok(true)
}

fn unattended_staged_pass(
    system: &mut System,
    held: &system::EnvironmentsLock,
    options: &ChangeOptions,
    had_live: bool,
    stage: bool,
) -> Result<StagedPassOutcome> {
    system.set_live_only(false);
    let staged_change = match system.plan(Request::Update, false) {
        Ok(change) => change,
        Err(error) => {
            if let Some(deferred) = error.downcast_ref::<PhasedUpdateDeferred>() {
                println!("{deferred}");
                if !options.plan.dry_run {
                    system::disarm_restage();
                }
                return Ok(StagedPassOutcome::None);
            }
            return Err(error);
        }
    };
    if !staged_change.is_empty()
        && let Some(reason) = staged_change.boot_reason()
    {
        let matching = if had_live && !options.plan.dry_run {
            None
        } else {
            system.matching_auto_staged_trial(staged_change.saved_plan())?
        };
        if let Some(trial) = matching {
            if !options.plan.dry_run {
                system::disarm_restage();
                system::clear_prefetched_upgrade();
            }
            println!(
                "Auto-staged trial {trial} is already up to date. Reboot when ready to use the new system."
            );
            return Ok(if stage {
                StagedPassOutcome::TrialReady
            } else {
                StagedPassOutcome::None
            });
        }
        if !stage {
            if options.plan.dry_run {
                if !had_live {
                    print_package_changes(staged_change.packages());
                }
                println!(
                    "Staged upgrade payloads would be fetched without creating a trial (reboot required because {reason})."
                );
                return Ok(StagedPassOutcome::None);
            }
            let (fetched, fetched_change) = match system.fetch(held, &staged_change) {
                Ok(count) => (count, staged_change),
                Err(error) if error.downcast_ref::<system::RetryBaseOnly>().is_some() => {
                    eprintln!(
                        "Warning: {error:#}. Pre-fetching staged upgrade with distribution publishers only."
                    );
                    system.set_base_only(true);
                    let base_staged = system.plan(Request::Update, false)?;
                    if base_staged.is_empty() || base_staged.boot_reason().is_none() {
                        system::disarm_restage();
                        system::clear_prefetched_upgrade();
                        return Ok(StagedPassOutcome::None);
                    }
                    if let Some(trial) =
                        system.matching_auto_staged_trial(base_staged.saved_plan())?
                    {
                        system::disarm_restage();
                        system::clear_prefetched_upgrade();
                        println!(
                            "Auto-staged trial {trial} is already up to date. Reboot when ready to use the new system."
                        );
                        return Ok(StagedPassOutcome::None);
                    }
                    let count = system.fetch(held, &base_staged)?;
                    (count, base_staged)
                }
                Err(error) => return Err(error),
            };
            let reason = fetched_change
                .boot_reason()
                .expect("pre-fetched staged upgrade has a reboot reason");
            system::disarm_restage();
            system::record_prefetched_upgrade(&fetched_change);
            if fetched == 0 {
                println!(
                    "Staged upgrade payloads are already cached (reboot required because {reason}). Run `cps upgrade` when ready to stage."
                );
            } else {
                println!(
                    "Fetched {fetched} payload(s) for staged upgrade (reboot required because {reason}). Run `cps upgrade` when ready to stage."
                );
            }
            return Ok(StagedPassOutcome::None);
        }
        if options.plan.dry_run {
            if !had_live {
                print_package_changes(staged_change.packages());
            }
            if let Some(trial) = system.pending_auto_staged_trial()? {
                println!("Pending auto-staged trial {trial} would be replaced.");
            }
            println!(
                "Upgrade would be auto-staged in a trial boot environment (reboot required because {reason})."
            );
            return Ok(StagedPassOutcome::TrialReady);
        }
        if !had_live {
            if staged_change.packages().is_empty() {
                println!("{}", staged_change.summary());
            } else {
                print_package_changes(staged_change.packages());
            }
            for effect in staged_change.service_effects() {
                println!("{effect}");
            }
        }
        let stage_options = system::ApplyOptions {
            auto_staged: true,
            restage_on_discard: false,
        };
        let staged = match system.apply_with_options(held, &staged_change, stage_options) {
            Ok(id) => (id, reason.to_owned()),
            Err(error) if error.downcast_ref::<system::RetryBaseOnly>().is_some() => {
                eprintln!(
                    "Warning: {error:#}. Auto-staging upgrade with distribution publishers only."
                );
                system.set_base_only(true);
                let base_staged = system.plan(Request::Update, false)?;
                let Some(base_reason) = base_staged.boot_reason().map(str::to_owned) else {
                    system::disarm_restage();
                    system::clear_prefetched_upgrade();
                    return Ok(StagedPassOutcome::None);
                };
                if base_staged.is_empty() {
                    system::disarm_restage();
                    system::clear_prefetched_upgrade();
                    return Ok(StagedPassOutcome::None);
                }
                if let Some(trial) = system.matching_auto_staged_trial(base_staged.saved_plan())? {
                    system::disarm_restage();
                    system::clear_prefetched_upgrade();
                    println!(
                        "Auto-staged trial {trial} is already up to date. Reboot when ready to use the new system."
                    );
                    return Ok(StagedPassOutcome::TrialReady);
                }
                (
                    system.apply_with_options(held, &base_staged, stage_options)?,
                    base_reason,
                )
            }
            Err(error) => return Err(error),
        };
        match staged {
            (Some(id), reason) => {
                println!(
                    "Auto-staged {id} (reboot required because {reason}). Reboot when ready to use the new system."
                );
                return Ok(StagedPassOutcome::TrialReady);
            }
            (None, _) => println!("Changes are available now."),
        }
    } else {
        if !options.plan.dry_run {
            if !had_live && staged_change.saved_plan().deferred_publishers().is_empty() {
                let _ = system.discard_pending_auto_staged(
                    held,
                    "because the running system is up to date",
                )?;
            }
            system::disarm_restage();
            system::clear_prefetched_upgrade();
        }
        if !had_live {
            println!("Nothing to do.");
        }
    }
    Ok(StagedPassOutcome::None)
}

/// Check whether `reboot-window` or `reboot-with-users` defers an automatic
/// reboot/handover, returning a human-readable reason when deferred.
pub(super) fn check_reboot_guards(
    policy: &UnattendedUpgradeConfig,
    now: jiff::civil::Time,
    active_users: impl FnOnce() -> Result<bool>,
) -> Option<String> {
    if let Some(window) = policy.reboot_window
        && !window.contains(now)
    {
        return Some(format!(
            "current local time {:02}:{:02} is outside reboot-window {window}",
            now.hour(),
            now.minute()
        ));
    }
    if !policy.reboot_with_users {
        match active_users() {
            Ok(true) => {
                return Some(
                    "interactive user session(s) are active (reboot-with-users is #false)".into(),
                );
            }
            Ok(false) => {}
            Err(error) => {
                return Some(format!("could not check active user sessions ({error:#})"));
            }
        }
    }
    None
}

fn maybe_trigger_unattended_reboot(
    system: &System,
    held: &system::EnvironmentsLock,
    policy: &UnattendedUpgradeConfig,
    reboot: UnattendedReboot,
    dry_run: bool,
) -> Result<()> {
    let action = match reboot {
        UnattendedReboot::Never => return Ok(()),
        UnattendedReboot::Reboot => "reboot",
        UnattendedReboot::Handover => "kernel handover",
    };
    if let Some(reason) = check_reboot_guards(
        policy,
        crate::clock::local_time(),
        system::has_active_user_sessions,
    ) {
        if dry_run {
            println!("Would defer automatic {action}: {reason}.");
        } else {
            println!("Deferring automatic {action}: {reason}.");
        }
        return Ok(());
    }
    if dry_run {
        println!("Would request automatic {action} into the auto-staged trial.");
        return Ok(());
    }
    match reboot {
        UnattendedReboot::Never => Ok(()),
        UnattendedReboot::Reboot => system.reboot(held),
        UnattendedReboot::Handover => system.handover(held),
    }
}

/// Refuse a plan saved on the running system for an image `--root` names.
fn check_system_updates(
    config: &Path,
    refresh: bool,
    json: bool,
    base_only: bool,
    live_only: bool,
    explain: Option<&str>,
) -> Result<Exit> {
    let report = System::check_updates(config, refresh, explain, base_only, live_only);
    if json {
        let mut out = io::stdout().lock();
        serde_json::to_writer_pretty(&mut out, &report)?;
        writeln!(out)?;
    } else {
        if let Some(trial) = &report.staged_trial {
            println!("Upgrade is already staged in auto-staged trial {trial}.");
        } else if report.status == UpdateStatus::UpToDate {
            println!("Up to date.");
        }
        if !report.deferred_publishers.is_empty() {
            println!(
                "Deferred publishers: {}",
                report
                    .deferred_publishers
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        for freshness in &report.publisher_freshness {
            println!("{freshness}");
        }
        for ended in &report.end_of_life {
            println!("{ended}");
        }
        if let Some(target) = &report.release {
            let release = &target.release;
            let state = match target.eligibility {
                ReleaseEligibility::Installed => "installed",
                ReleaseEligibility::Eligible => "eligible",
                ReleaseEligibility::Deferred => "deferred",
            };
            println!(
                "Release {}/{} {} at {}% rollout ({state})",
                release.publisher,
                release.profile,
                release.identity,
                release.publication.rollout_percentage
            );
        }
        if let Some(deferred) = &report.phased_update {
            println!("{deferred}");
        }
        for advisory in &report.advisories {
            let fixed = advisory
                .fixed
                .as_ref()
                .map_or_else(|| "none".to_owned(), ToString::to_string);
            let mut meta = Vec::new();
            if let Some(severity) = advisory.severity {
                meta.push(format!("severity: {}", severity.as_str()));
            }
            if !advisory.cves.is_empty() {
                meta.push(advisory.cves.join(", "));
            }
            let suffix = if meta.is_empty() {
                String::new()
            } else {
                format!(" [{}]", meta.join("; "))
            };
            println!(
                "{}{} affects cps://{}/{} {}. Fixed in {}. {}",
                advisory.id,
                suffix,
                advisory.publisher,
                advisory.package,
                advisory.affected,
                fixed,
                advisory.summary
            );
            if let Some(action) = &advisory.action {
                println!("Operator action for {}. {action}", advisory.id);
            }
        }
        print_package_changes(&report.changes);
        for update in &report.held_back {
            println!(
                "Held back cps://{}/{} {} → {} ({})",
                update.publisher, update.name, update.installed, update.available, update.reason
            );
        }
        for blocker in &report.blockers {
            eprintln!("cps: {blocker}");
        }
        if let Some(reason) = &report.reboot_reason {
            println!("A reboot will be required because {reason}.");
        } else if report.status == UpdateStatus::UpdatesAvailable {
            println!("Changes can be applied to the running system.");
        }
        if let Some(cached) = report.payloads_cached {
            if cached {
                println!("Payloads are already cached.");
            } else if let Some(bytes) = report.download_bytes.filter(|&bytes| bytes > 0) {
                println!("Payloads to download: {}.", format_bytes(bytes));
            } else {
                println!("Payloads need to be fetched.");
            }
        }
    }
    Ok(match report.status {
        UpdateStatus::Blocked => Exit::Error,
        UpdateStatus::UpdatesAvailable => Exit::Found,
        UpdateStatus::UpToDate | UpdateStatus::Deferred => Exit::Ok,
    })
}

pub(super) fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let value = bytes as f64;
    if value >= GIB {
        format!("{:.1} GiB", value / GIB)
    } else if value >= MIB {
        format!("{:.1} MiB", value / MIB)
    } else if value >= KIB {
        format!("{:.1} KiB", value / KIB)
    } else {
        format!("{bytes} B")
    }
}
