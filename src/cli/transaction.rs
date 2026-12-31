use super::args::parse_repository;
use super::{
    Exit, args::Image, args::Target, args::TriggerSandbox, change::print_applied,
    output::print_json, output::write_package_changes,
};
use crate::system::System;
use crate::{
    Plan, abort_inactive, apply_inactive, fetch_plan_with_archives, resume_inactive,
    transaction_details, transaction_history, transaction_status,
};
use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use serde::Serialize;
use std::{
    fs::{self},
    io::{self, Write},
    path::{Path, PathBuf},
};

#[derive(Subcommand)]
pub(super) enum TransactionCommand {
    /// Fetch the verified payloads required by a saved plan
    Fetch {
        #[command(flatten)]
        target: Target,
        /// Use a synced historical archive for pinned metadata and matching payloads
        #[arg(long = "archive-cache", value_name = "PUBLISHER=PATH", value_parser = parse_repository)]
        archive_caches: Vec<(String, PathBuf)>,
        plan: PathBuf,
    },
    /// Apply or resume a saved plan
    Apply {
        #[command(flatten)]
        target: Target,
        #[command(flatten)]
        triggers: TriggerSandbox,
        /// Validate the plan against cached payloads without applying it
        #[arg(short = 'n', long)]
        dry_run: bool,
        /// Stage a staged plan as a trial without selecting it for the next boot
        #[arg(long, conflicts_with = "dry_run")]
        no_select: bool,
        plan: PathBuf,
    },
    /// Show an interrupted transaction, a pending reboot, or a saved plan's progress
    Status {
        #[command(flatten)]
        target: Target,
        /// Report the progress of this saved plan instead
        #[arg(long, value_name = "PLAN")]
        plan: Option<PathBuf>,
        /// Validate an unapplied plan against cached payloads
        #[arg(long, requires = "plan")]
        validate: bool,
        #[arg(long)]
        json: bool,
    },
    /// Finish an interrupted transaction
    Resume {
        #[command(flatten)]
        target: Target,
        #[command(flatten)]
        triggers: TriggerSandbox,
        /// Restore damaged managed paths from verified local payloads before retrying final actions
        #[arg(long)]
        repair: bool,
    },
    /// Undo an interrupted transaction and keep the committed revision
    Abort {
        #[command(flatten)]
        target: Target,
        #[command(flatten)]
        triggers: TriggerSandbox,
        /// Download missing package payloads from each publisher's mirror first
        #[arg(long)]
        fetch: bool,
    },
    /// List completed transactions, most recent first, or show one
    History {
        #[command(flatten)]
        image: Image,
        /// Show at most this many transactions
        #[arg(long, default_value_t = 20, conflicts_with = "plan")]
        limit: u32,
        #[arg(long)]
        json: bool,
        /// Show the recorded details of this completed plan
        #[arg(value_name = "PLAN_SHA256")]
        plan: Option<String>,
    },
}

pub(super) fn run(command: TransactionCommand) -> Result<Exit> {
    match command {
        TransactionCommand::Fetch {
            target,
            archive_caches,
            plan,
        } => {
            let saved = load_plan(&plan)?;
            let count = match target.root {
                Some(root) => {
                    image_plan(&saved)?;
                    fetch_plan_with_archives(&root, &saved, &archive_caches)?
                }
                None => {
                    system_plan(&saved)?;
                    let system = System::load(&target.config)?;
                    let _lock = system.lock()?;
                    system.fetch_saved(&saved, &archive_caches)?
                }
            };
            println!("Verified {count} plan payloads");
        }
        TransactionCommand::Apply {
            target,
            triggers,
            dry_run,
            no_select,
            plan,
        } => {
            let saved = load_plan(&plan)?;
            match target.root {
                Some(root) => {
                    image_plan(&saved)?;
                    ensure!(
                        !no_select,
                        "--no-select prepares a trial on the running system; omit --root"
                    );
                    if !saved.changes_image() {
                        // A plan that changes nothing still has to be current.
                        crate::validate_plan(&root, &saved)?;
                        println!("Nothing to do.");
                    } else if dry_run {
                        crate::validate_plan(&root, &saved)?;
                        println!("Plan validated against cached payloads");
                    } else {
                        println!(
                            "Image revision {}",
                            apply_inactive(&root, &saved, triggers.sandbox)?
                        );
                    }
                }
                None if no_select => prepare_saved_system_plan(&target.config, saved)?,
                None => apply_saved_system_plan(&target.config, saved, dry_run)?,
            }
        }
        TransactionCommand::Status {
            target,
            plan,
            validate,
            json,
        } => match (target.root, plan) {
            (Some(root), Some(path)) => print_progress(
                &crate::transaction_progress(&root, &load_plan(&path)?, validate)?,
                json,
            )?,
            (Some(root), None) => print_image_status(&root, json)?,
            (None, Some(path)) => {
                let system = System::load(&target.config)?;
                let held = system.lock()?;
                print_progress(
                    &system.transaction_progress(&held, &load_plan(&path)?, validate)?,
                    json,
                )?;
            }
            (None, None) => print_system_status(&System::load(&target.config)?, json)?,
        },
        TransactionCommand::Resume {
            target,
            triggers,
            repair,
        } => match target.root {
            Some(root) => {
                let aborting = transaction_status(&root)?
                    .pending
                    .is_some_and(|pending| pending.aborting);
                if let Some(revision) = resume_inactive(&root, repair, triggers.sandbox)? {
                    if aborting {
                        println!("Aborted the pending transaction");
                    }
                    println!("Image revision {revision}");
                } else {
                    println!("No pending transaction");
                }
            }
            None => {
                let system = System::load(&target.config)?;
                let held = system.lock()?;
                let aborting = transaction_status(Path::new("/"))?
                    .pending
                    .is_some_and(|pending| pending.aborting);
                let revision = if repair {
                    system.resume_with_repair(&held)?
                } else {
                    system.resume(&held)?
                };
                if let Some(revision) = revision {
                    if aborting {
                        println!(
                            "Aborted the live transaction; package revision {revision} remains."
                        );
                    } else {
                        println!("Recovered the live transaction at package revision {revision}.");
                    }
                } else {
                    println!("No pending transaction.");
                }
            }
        },
        TransactionCommand::Abort {
            target,
            triggers,
            fetch,
        } => {
            let revision = if let Some(root) = target.root {
                abort_inactive(&root, fetch, triggers.sandbox)?
            } else {
                let system = System::load(&target.config)?;
                let held = system.lock()?;
                system.abort(&held, fetch)?
            };
            if let Some(revision) = revision {
                println!("Aborted the pending transaction");
                println!("Image revision {revision}");
            } else {
                println!("No pending transaction");
            }
        }
        TransactionCommand::History {
            image,
            limit,
            json,
            plan,
        } => {
            if let Some(plan) = plan {
                let entry = transaction_details(&image.root, &plan)?;
                if json {
                    print_json(&entry)?;
                } else {
                    print_history_entry(&entry)?;
                }
            } else {
                let history = transaction_history(&image.root, limit)?;
                if json {
                    print_json(&history)?;
                } else {
                    let mut out = io::stdout().lock();
                    writeln!(out, "REVISION\tPLAN\tOPERATION")?;
                    for entry in history {
                        writeln!(
                            out,
                            "{}\t{}\t{}",
                            entry.revision, entry.plan_id, entry.operation
                        )?;
                    }
                }
            }
        }
    }
    Ok(Exit::Ok)
}

fn image_plan(plan: &crate::Plan) -> Result<()> {
    ensure!(
        plan.system.is_none(),
        "the plan was saved on the running system; run it without --root"
    );
    Ok(())
}

/// Refuse a plan saved for an image on the running system.
fn system_plan(plan: &crate::Plan) -> Result<()> {
    ensure!(
        plan.system.is_some(),
        "the plan was saved for an image; run it with --root naming that image"
    );
    Ok(())
}

/// Run a plan saved on the running system the way it was saved: in place,
/// staged in a trial boot environment, or as a recovery root.
fn apply_saved_system_plan(config: &Path, plan: crate::Plan, dry_run: bool) -> Result<()> {
    system_plan(&plan)?;
    let system = System::load(config)?;
    let held = system.lock()?;
    let change = system.saved_change(plan)?;
    println!("{}", change.summary());
    if dry_run {
        crate::validate_plan(Path::new("/"), change.saved_plan())?;
        println!("Plan validated against cached payloads");
        return Ok(());
    }
    match change.mode() {
        crate::plan::SystemMode::Recovery => {
            let root = system.prepare_recovery(&held, &change)?;
            println!("Prepared recovery root {}", root.display());
        }
        _ => print_applied(
            system.apply(&held, &change)?.as_deref(),
            change.saved_plan(),
        ),
    }
    Ok(())
}

/// Stage a saved staged plan as a trial that stays unselected until
/// `cps boot activate --prepared PLAN_ID`.
fn prepare_saved_system_plan(config: &Path, plan: crate::Plan) -> Result<()> {
    system_plan(&plan)?;
    let system = System::load(config)?;
    let held = system.lock()?;
    let change = system.saved_change(plan)?;
    println!("{}", change.summary());
    let id = system.prepare(&held, &change)?;
    let plan_id = change.saved_plan().id()?;
    println!(
        "Prepared trial {id} for plan {plan_id}. The current system stays selected for the next \
         boot; select the trial with `cps boot activate --prepared {plan_id}`."
    );
    Ok(())
}

fn print_progress(progress: &crate::TransactionProgress, json: bool) -> Result<()> {
    if json {
        return print_json(progress);
    }
    let phase = serde_json::to_value(progress.phase)?;
    let phase = phase.as_str().unwrap_or_default().replace('_', " ");
    let mut out = io::stdout().lock();
    writeln!(out, "Plan {}", progress.plan_id)?;
    writeln!(out, "Phase {phase}")?;
    writeln!(out, "Revision {}", progress.revision)?;
    if let Some(environment) = &progress.boot_environment {
        writeln!(out, "Boot environment {environment}")?;
    }
    Ok(())
}

fn print_history_entry(entry: &crate::HistoryEntry) -> Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "Plan {}", entry.plan_id)?;
    let Some(details) = &entry.details else {
        writeln!(out, "Revision {}", entry.revision)?;
        writeln!(out, "Operation {}", entry.operation)?;
        writeln!(
            out,
            "Another CPS version recorded the other details of this transaction"
        )?;
        return Ok(());
    };
    writeln!(
        out,
        "Revision {} from {} revision {}",
        entry.revision, details.base_image, details.base_revision
    )?;
    writeln!(out, "Operation {}", details.request.operation())?;
    write_package_changes(&mut out, &details.package_changes)?;
    for change in &details.intent_changes {
        let mark = if change.requested {
            "locally requested"
        } else {
            "automatic"
        };
        writeln!(out, "Mark {} as {mark}", change.package)?;
    }
    for change in &details.freeze_changes {
        match &change.to {
            Some(frozen) => writeln!(out, "Freeze {} at {}", change.name, frozen.version)?,
            None => writeln!(out, "Unfreeze {}", change.name)?,
        }
    }
    writeln!(
        out,
        "{} path changes, {} payload bytes, {} systemd actions",
        details.planned_path_changes, details.payload_bytes, details.systemd_actions
    )?;
    if let Some(release) = &details.kernel_release {
        writeln!(out, "Kernel {release}")?;
    }
    for (publisher, catalog) in &details.catalogs {
        writeln!(out, "Catalog {publisher} {catalog}")?;
    }
    Ok(())
}

fn print_image_status(root: &Path, json: bool) -> Result<()> {
    let status = transaction_status(root)?;
    if json {
        return print_json(&status);
    }
    let mut out = io::stdout().lock();
    let Some(pending) = status.pending else {
        writeln!(out, "Image revision {}", status.revision)?;
        writeln!(out, "No pending transaction")?;
        return write_config_updates(&mut out, &status.config_updates);
    };
    writeln!(out, "{}", pending.plan_summary)?;
    writeln!(
        out,
        "Pending plan {} targets revision {}",
        pending.plan_id, pending.target_revision
    )?;
    let option = if pending.live { "" } else { " --root IMAGE" };
    if pending.aborting {
        writeln!(out, "Abort in progress")?;
        writeln!(out, "Finish with cps abort{option}")?;
    } else {
        writeln!(
            out,
            "{}",
            if pending.files_ready && pending.live {
                "Live actions pending"
            } else if pending.files_ready {
                "Offline actions pending"
            } else {
                "File writes pending"
            }
        )?;
        writeln!(
            out,
            "Recover with cps resume{option}, or undo with cps abort{option}"
        )?;
    }
    Ok(())
}

fn write_config_updates(out: &mut impl Write, updates: &[String]) -> Result<()> {
    if !updates.is_empty() {
        writeln!(
            out,
            "Configuration updates to review: {}. Run cps config list.",
            updates.len()
        )?;
    }
    Ok(())
}

fn print_system_status(system: &System, json: bool) -> Result<()> {
    let (running, entries) = system.boot_status()?;
    let status = transaction_status(Path::new("/"))?;
    let next_entry = entries
        .iter()
        .find(|entry| entry.is_default && entry.id != running);
    let next_boot = next_entry.map(|entry| entry.id.clone());
    let next_boot_auto_staged = next_entry.is_some_and(|entry| entry.auto_staged);
    let trial = entries
        .iter()
        .any(|entry| entry.id == running && entry.tries_left.is_some());
    let prefetched_upgrade =
        if status.pending.is_none() && !trial && !(next_boot.is_some() && !next_boot_auto_staged) {
            system.prefetched_upgrade()
        } else {
            None
        };
    let freshness = system.publisher_freshness();
    let ended = system.ended_tracks();
    if json {
        /// The `--root` status fields, plus the running system's boot and
        /// publisher state.
        #[derive(Serialize)]
        struct SystemStatus<'a> {
            #[serde(flatten)]
            transaction: &'a crate::apply::TransactionStatus,
            running: &'a str,
            next_boot: Option<String>,
            next_boot_auto_staged: bool,
            trial: bool,
            #[serde(skip_serializing_if = "Option::is_none")]
            prefetched_upgrade: Option<crate::system::PrefetchedUpgrade>,
            publishers: Vec<crate::repo::release::PublisherFreshness>,
            #[serde(skip_serializing_if = "Option::is_none")]
            publisher_error: Option<String>,
            #[serde(skip_serializing_if = "Vec::is_empty")]
            end_of_life: Vec<crate::image::publishers::EndedTrack>,
        }
        let (publishers, publisher_error) = match freshness {
            Ok(report) => (report, None),
            Err(error) => (Vec::new(), Some(format!("{error:#}"))),
        };
        let (end_of_life, publisher_error) = match ended {
            Ok(ended) => (ended, publisher_error),
            Err(error) => (Vec::new(), publisher_error.or(Some(format!("{error:#}")))),
        };
        return print_json(&SystemStatus {
            transaction: &status,
            running: &running,
            next_boot,
            next_boot_auto_staged,
            trial,
            prefetched_upgrade,
            publishers,
            publisher_error,
            end_of_life,
        });
    }
    let mut out = io::stdout().lock();
    writeln!(
        out,
        "Running {running}, package revision {}",
        status.revision
    )?;
    if let Some(pending) = status.pending {
        if pending.aborting {
            writeln!(
                out,
                "Transaction {} is being aborted. Run cps abort.",
                pending.plan_id
            )?;
        } else {
            writeln!(
                out,
                "Transaction {} is incomplete. Run cps resume, or cps abort to undo it.",
                pending.plan_id
            )?;
        }
    }
    if let Some(next) = next_boot {
        if next_boot_auto_staged {
            writeln!(out, "Reboot pending into {next} (auto-staged).")?;
        } else {
            writeln!(out, "Reboot pending into {next}.")?;
        }
    } else if trial {
        writeln!(out, "This system is running as a trial.")?;
    } else {
        writeln!(out, "No reboot pending.")?;
    }
    write_config_updates(&mut out, &status.config_updates)?;
    if let Some(prefetched) = prefetched_upgrade {
        writeln!(out, "{}", format_prefetched_upgrade_line(&prefetched))?;
    }
    match freshness {
        Ok(report) => {
            for freshness in report {
                writeln!(out, "{freshness}")?;
            }
        }
        Err(error) => eprintln!("cps: cannot report publisher freshness: {error:#}"),
    }
    match ended {
        Ok(ended) => {
            for ended in ended {
                writeln!(out, "{ended}")?;
            }
        }
        Err(error) => eprintln!("cps: cannot report publisher tracks: {error:#}"),
    }
    Ok(())
}

pub(super) fn format_prefetched_upgrade_line(
    prefetched: &crate::system::PrefetchedUpgrade,
) -> String {
    if let Some(reason) = &prefetched.reboot_reason {
        format!(
            "Pre-fetched upgrade ready ({}; reboot required because {reason}). Run cps upgrade to apply.",
            prefetched.summary
        )
    } else {
        format!(
            "Pre-fetched upgrade ready ({}). Run cps upgrade to apply.",
            prefetched.summary
        )
    }
}

pub(super) fn load_plan(path: &Path) -> Result<Plan> {
    serde_json::from_slice(&fs::read(path)?)
        .with_context(|| format!("reading plan {}", path.display()))
}
