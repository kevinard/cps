use super::{
    Exit,
    args::Image,
    change::{ChangeOptions, PlanArgs, change},
    output::print_json,
};
use crate::query::list_facets;
use crate::{ConfigChoice, Request, list_config_updates};
use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use serde::Serialize;
use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, Write},
};

#[derive(Subcommand)]
pub(super) enum FacetCommand {
    /// List facet rules, or show which rule decides each named facet
    List {
        #[command(flatten)]
        image: Image,
        /// Resolve facets for this installed package, including per-package rules;
        /// without FACET arguments, show every facet its actions use
        #[arg(long)]
        package: Option<String>,
        /// Show the effective value of these facets instead of listing rules
        #[arg(value_name = "FACET")]
        facets: Vec<String>,
        #[arg(long)]
        json: bool,
    },
    /// Change facet rules for installed package actions
    Set {
        #[command(flatten)]
        change: ChangeOptions,
        /// Also apply the PACKAGE:FACET rules to each package's installed dependencies
        #[arg(long)]
        with_dependencies: bool,
        /// FACET, PREFIX.*, or * for the whole image; PACKAGE:FACET or PREFIX/*:FACET for
        /// packages; `default` removes the rule
        #[arg(required = true, value_name = "[PACKAGE:]FACET=true|false|default")]
        facets: Vec<String>,
    },
}

pub(super) fn run_facet(command: FacetCommand) -> Result<Exit> {
    match command {
        FacetCommand::Set {
            change: options,
            with_dependencies,
            facets,
        } => {
            let request = Request::ChangeFacet {
                facets: parse_facet_changes(facets)?,
                with_dependencies,
            };
            change(options, request)?;
        }
        FacetCommand::List {
            image,
            package,
            facets,
            json,
        } => {
            let root = image.root;
            if package.is_none() && facets.is_empty() {
                let rows = list_facets(&root)?;
                if json {
                    print_json(&rows)?;
                } else {
                    let mut out = io::stdout().lock();
                    writeln!(out, "RULE\tVALUE\tSOURCE")?;
                    for row in rows {
                        let scope = if row.with_dependencies {
                            " with-dependencies"
                        } else {
                            ""
                        };
                        writeln!(out, "{}\t{}\t{}{scope}", row.rule, row.value, row.source)?;
                    }
                }
            } else {
                let rows = crate::query::facet_values(&root, package.as_deref(), &facets)?;
                if json {
                    print_json(&rows)?;
                } else {
                    let mut out = io::stdout().lock();
                    writeln!(out, "FACET\tVALUE\tRULE")?;
                    for row in rows {
                        writeln!(out, "{}\t{}\t{}", row.facet, row.value, row.source)?;
                    }
                }
            }
        }
    }
    Ok(Exit::Ok)
}

#[derive(Subcommand)]
pub(super) enum VariantCommand {
    /// List the image's variant values, including arch
    List {
        #[command(flatten)]
        image: Image,
        #[arg(long)]
        json: bool,
    },
    /// Change variants other than arch for installed package actions
    Set {
        #[command(flatten)]
        change: ChangeOptions,
        /// Unset a variant
        #[arg(long, value_name = "NAME")]
        unset: Vec<String>,
        #[arg(value_name = "NAME=VALUE", required_unless_present = "unset")]
        variants: Vec<String>,
    },
}

pub(super) fn run_variant(command: VariantCommand) -> Result<Exit> {
    match command {
        VariantCommand::Set {
            change: options,
            unset,
            variants,
        } => {
            let request = Request::ChangeVariant {
                variants: parse_variant_changes(variants, unset)?,
            };
            change(options, request)?;
        }
        VariantCommand::List { image, json } => {
            let variants = crate::query::list_variants(&image.root)?;
            if json {
                print_json(&variants)?;
            } else {
                let mut out = io::stdout().lock();
                writeln!(out, "VARIANT\tVALUE")?;
                for (name, value) in variants {
                    writeln!(out, "{name}\t{value}")?;
                }
            }
        }
    }
    Ok(Exit::Ok)
}

#[derive(Subcommand)]
pub(super) enum MediatorCommand {
    /// Show preferred and active providers for mediated links
    List {
        #[command(flatten)]
        image: Image,
        #[arg(long)]
        json: bool,
    },
    /// Select the provider of a mediated link group
    Set {
        #[command(flatten)]
        change: ChangeOptions,
        group: String,
        /// Provider to select; omit it to restore the default
        provider: Option<String>,
    },
}

pub(super) fn run_mediator(command: MediatorCommand) -> Result<Exit> {
    match command {
        MediatorCommand::Set {
            change: options,
            group,
            provider,
        } => change(options, Request::SetMediator { group, provider })?,
        MediatorCommand::List { image, json } => {
            let rows = crate::query::list_mediators(&image.root)?;
            if json {
                print_json(&rows)?;
            } else {
                let mut out = io::stdout().lock();
                writeln!(out, "MEDIATOR\tPREFERRED\tSELECTED\tPROVIDERS")?;
                for row in rows {
                    writeln!(
                        out,
                        "{}\t{}\t{}\t{}",
                        row.group,
                        row.preferred.as_deref().unwrap_or("-"),
                        row.selected.as_deref().unwrap_or("-"),
                        row.providers
                            .keys()
                            .map(String::as_str)
                            .collect::<Vec<_>>()
                            .join(", ")
                    )?;
                }
            }
        }
    }
    Ok(Exit::Ok)
}

#[derive(Subcommand)]
pub(super) enum TriggerCommand {
    /// List an image's active triggers with what they watch and generate
    List {
        #[command(flatten)]
        image: Image,
        #[arg(long)]
        json: bool,
    },
    /// Run triggers now, for example after a local /etc change they read
    #[command(after_help = "\
Runs each PACKAGE:NAME trigger, then the triggers that watch its outputs, as
a transaction of its own. A run that changes boot artifacts, such as an
initramfs, is staged like other boot changes.

Example:
  sudo cps trigger run system/dracut:initramfs")]
    Run {
        #[command(flatten)]
        change: ChangeOptions,
        /// Triggers to run, as PACKAGE:NAME
        #[arg(required = true, value_name = "PACKAGE:NAME")]
        triggers: Vec<String>,
    },
}

pub(super) fn run_trigger(command: TriggerCommand) -> Result<Exit> {
    match command {
        TriggerCommand::Run {
            change: options,
            triggers,
        } => change(options, Request::RunTriggers { triggers })?,
        TriggerCommand::List { image, json } => {
            let rows = crate::query::list_triggers(&image.root)?;
            if json {
                print_json(&rows)?;
            } else {
                let mut out = io::stdout().lock();
                writeln!(out, "TRIGGER\tOUTPUTS")?;
                for row in rows {
                    let outputs = if row.outputs.is_empty() {
                        "-".into()
                    } else {
                        row.outputs.join(", ")
                    };
                    writeln!(out, "{}\t{outputs}", row.trigger)?;
                }
            }
        }
    }
    Ok(Exit::Ok)
}

#[derive(Subcommand)]
pub(super) enum ConfigCommand {
    /// List pending vendor configuration copies
    List {
        #[command(flatten)]
        image: Image,
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
    },
    /// Compare preserved configuration files with their packaged defaults
    #[command(after_help = "\
Reports every preserved configuration path that installed packages manage as
unchanged, modified, deleted, or unreadable, whether or not a vendor update is
pending. Files that no package manages are not listed. Exits with 3 when any
path is not unchanged.")]
    Status {
        #[command(flatten)]
        image: Image,
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
    },
    /// Compare a preserved configuration file with its verified pending vendor copy
    Diff {
        #[command(flatten)]
        image: Image,
        path: String,
    },
    /// Keep the local copy or take the vendor copy of a pending configuration update
    Resolve {
        #[command(flatten)]
        plan: PlanArgs,
        /// Which copy to keep
        #[arg(long, value_enum)]
        take: ConfigChoice,
        /// Preserved configuration file, absolute or relative to the image root
        path: String,
    },
}

pub(super) fn run_config(command: ConfigCommand) -> Result<Exit> {
    match command {
        ConfigCommand::Resolve { plan, take, path } => {
            let path = path.strip_prefix('/').unwrap_or(&path).to_owned();
            change(plan.into(), Request::ResolveConfig { path, take })?;
        }
        ConfigCommand::Diff { image, path } => {
            let root = image.root;
            let relative = path.strip_prefix('/').unwrap_or(&path);
            let saved = crate::saved_etc_versions(&root)?
                .into_iter()
                .rfind(|(_, saved, _)| saved == relative);
            if let Some((_, _, copy)) = saved
                && !crate::list_config_updates(&root)?
                    .iter()
                    .any(|update| update.path == relative)
            {
                let dir = tempfile::tempdir()?;
                let current = dir.path().join("current");
                let saved = dir.path().join("saved");
                crate::plan::saved_diff_inputs(
                    &root,
                    relative,
                    &copy,
                    &mut File::create_new(&current)?,
                    &mut File::create_new(&saved)?,
                )?;
                let status = std::process::Command::new("/usr/bin/diff")
                    .args(["-u", "--label", "current", "--label", "saved", "--"])
                    .arg(current)
                    .arg(saved)
                    .status()
                    .context("running /usr/bin/diff")?;
                return match status.code() {
                    Some(0) => Ok(Exit::Ok),
                    Some(1) => Ok(Exit::Found),
                    _ => anyhow::bail!("configuration diff failed with {status}"),
                };
            }
            let dir = tempfile::tempdir()?;
            let local = dir.path().join("local");
            let vendor = dir.path().join("vendor");
            crate::config_diff_inputs(
                &root,
                &path,
                &mut File::create_new(&local)?,
                &mut File::create_new(&vendor)?,
            )?;
            let status = std::process::Command::new("/usr/bin/diff")
                .args(["-u", "--label", "local", "--label", "vendor", "--"])
                .arg(local)
                .arg(vendor)
                .status()
                .context("running /usr/bin/diff")?;
            return match status.code() {
                Some(0) => Ok(Exit::Ok),
                Some(1) => Ok(Exit::Found),
                _ => anyhow::bail!("configuration diff failed with {status}"),
            };
        }
        ConfigCommand::Status { image, json } => {
            let rows = crate::plan::config_status(&image.root)?;
            let drift = rows
                .iter()
                .any(|row| row.state != crate::plan::ConfigState::Unchanged);
            if json {
                print_json(&rows)?;
            } else {
                let mut out = io::stdout().lock();
                writeln!(out, "STATE\tUPDATE\tPATH\tPACKAGES")?;
                for row in &rows {
                    let update = if row.update_pending { "pending" } else { "-" };
                    writeln!(
                        out,
                        "{}\t{update}\t{}\t{}",
                        row.state.as_str(),
                        row.path,
                        row.packages.join(", ")
                    )?;
                    if let Some(error) = &row.error {
                        eprintln!("warning: {}: {error}", row.path);
                    }
                }
            }
            return Ok(if drift { Exit::Found } else { Exit::Ok });
        }
        ConfigCommand::List { image, json } => {
            let root = image.root;
            let updates = list_config_updates(&root)?;
            let saved = crate::saved_etc_versions(&root)?;
            if json {
                #[derive(Serialize)]
                struct Saved<'a> {
                    revision: &'a u64,
                    path: &'a String,
                    copy: &'a String,
                }
                print_json(&serde_json::json!({
                    "pending": updates,
                    "saved": saved
                        .iter()
                        .map(|(revision, path, copy)| Saved { revision, path, copy })
                        .collect::<Vec<_>>(),
                }))?;
            } else if updates.is_empty() && saved.is_empty() {
                writeln!(io::stdout().lock(), "No pending configuration updates")?;
            } else {
                let mut out = io::stdout().lock();
                writeln!(out, "STATUS\tREVISION\tPATH\tVENDOR COPY")?;
                for (revision, path, copy) in &saved {
                    writeln!(out, "saved local\t{revision}\t{path:?}\t{copy:?}")?;
                }
                for update in updates {
                    let status = if update.vendor_available {
                        "pending"
                    } else {
                        "vendor copy unavailable"
                    };
                    writeln!(
                        out,
                        "{status}\t{}\t{}\t{}",
                        update.revision, update.path, update.vendor_copy
                    )?;
                }
            }
        }
    }
    Ok(Exit::Ok)
}

fn parse_variant_changes(
    entries: Vec<String>,
    unset: Vec<String>,
) -> Result<BTreeMap<String, Option<String>>> {
    let mut variants = BTreeMap::new();
    let changes = entries
        .iter()
        .map(|entry| {
            let (name, value) = entry.split_once('=').context("expected NAME=VALUE")?;
            anyhow::Ok((name.to_owned(), Some(value.to_owned())))
        })
        .chain(unset.into_iter().map(|name| Ok((name, None))));
    for change in changes {
        let (name, value) = change?;
        ensure!(
            variants.insert(name.clone(), value).is_none(),
            "duplicate variant {name}"
        );
    }
    ensure!(!variants.is_empty(), "specify at least one variant change");
    Ok(variants)
}

fn parse_facet_changes(entries: Vec<String>) -> Result<BTreeMap<String, Option<bool>>> {
    let mut facets = BTreeMap::new();
    for entry in entries {
        let (name, value) = entry
            .split_once('=')
            .context("expected [PACKAGE:]FACET=true|false|default")?;
        let value = if value == "default" {
            None
        } else {
            Some(
                value
                    .parse()
                    .context("facet value must be true, false, or default")?,
            )
        };
        ensure!(
            facets.insert(name.to_owned(), value).is_none(),
            "duplicate facet {name}"
        );
    }
    Ok(facets)
}
