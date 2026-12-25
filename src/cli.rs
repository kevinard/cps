use clap::{CommandFactory, FromArgMatches};
mod args;
mod boot;
mod build;
mod change;
mod config;
mod output;
mod publish;
mod publisher;
mod query;
mod repo;
#[cfg(test)]
mod tests;
mod transaction;
mod tree;

use anyhow::Result;
use clap::{Parser, Subcommand};
use std::process::ExitCode;

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    #[command(flatten)]
    Change(change::ChangeCommand),
    /// List or change facet rules
    Facet {
        #[command(subcommand)]
        command: config::FacetCommand,
    },
    /// List or change variants other than arch
    Variant {
        #[command(subcommand)]
        command: config::VariantCommand,
    },
    /// List or select providers for mediated links
    Mediator {
        #[command(subcommand)]
        command: config::MediatorCommand,
    },
    /// Review preserved configuration and resolve pending changes to it
    Config {
        #[command(subcommand)]
        command: config::ConfigCommand,
    },
    /// List triggers or run them after local changes
    Trigger {
        #[command(subcommand)]
        command: config::TriggerCommand,
    },
    #[command(flatten)]
    Transaction(transaction::TransactionCommand),
    #[command(flatten)]
    Query(query::QueryCommand),
    /// Manage an image's ordered set of trusted publishers
    Publisher {
        #[command(subcommand)]
        command: publisher::PublisherCommand,
    },
    /// Create, compare, lock, and write images
    Image {
        #[command(subcommand)]
        command: boot::ImageCommand,
    },
    /// Stage, activate, and manage boot environments
    Boot {
        #[command(subcommand)]
        command: boot::BootCommand,
    },
    /// Experiment with running kernel patches and state handover
    Kernel {
        #[command(subcommand)]
        command: crate::kernel::KernelCommand,
    },
    #[command(flatten)]
    Build(build::BuildCommand),
    /// Check, bump, build, and branch a recipe repository configured by repo.kdl
    Tree {
        #[command(subcommand)]
        command: tree::TreeCommand,
    },
    /// Publish manifests, build bundles, or releases to a local repository
    Publish {
        #[command(subcommand)]
        command: publish::PublishCommand,
    },
    /// Manage a publisher repository, its trust root, and its TUF mirrors
    Repo {
        #[command(subcommand)]
        command: repo::RepoCommand,
    },
}

fn run(command: Command) -> Result<Exit> {
    match command {
        Command::Change(command) => change::run(command),
        Command::Transaction(command) => transaction::run(command),
        Command::Query(command) => query::run(command),
        Command::Build(command) => build::run(command),
        Command::Tree { command } => tree::run(command),
        Command::Facet { command } => config::run_facet(command),
        Command::Variant { command } => config::run_variant(command),
        Command::Mediator { command } => config::run_mediator(command),
        Command::Config { command } => config::run_config(command),
        Command::Trigger { command } => config::run_trigger(command),
        Command::Publisher { command } => publisher::run(command),
        Command::Image { command } => boot::run_image(command),
        Command::Boot { command } => boot::run_boot(command),
        Command::Kernel { command } => {
            command.run()?;
            Ok(Exit::Ok)
        }
        Command::Publish { command } => {
            publish::run(command)?;
            Ok(Exit::Ok)
        }
        Command::Repo { command } => {
            repo::run(command)?;
            Ok(Exit::Ok)
        }
    }
}

/// Top-level commands by task, in the order `cps --help` lists them.
const COMMAND_GROUPS: &[(&str, &[&str])] = &[
    (
        "Change packages",
        &[
            "install",
            "remove",
            "autoremove",
            "upgrade",
            "repair",
            "revert",
            "freeze",
            "unfreeze",
            "mark",
        ],
    ),
    (
        "Inspect packages",
        &[
            "list", "search", "info", "policy", "owner", "contents", "deps", "rdeps", "why",
            "verify",
        ],
    ),
    (
        "Configure an image",
        &[
            "facet",
            "variant",
            "mediator",
            "config",
            "trigger",
            "publisher",
        ],
    ),
    (
        "Transactions and recovery",
        &["status", "history", "resume", "abort", "fetch", "apply"],
    ),
    ("Images and boot environments", &["image", "boot", "kernel"]),
    (
        "Build packages",
        &[
            "source", "recipe", "manifest", "build", "develop", "debug", "tree",
        ],
    ),
    ("Publish packages", &["publish", "repo"]),
];

const TOP_LEVEL_EXAMPLES: &str = "\
Commands act on the running system unless --root names an offline image.
Run cps COMMAND --help for a command's options and examples.";

/// The command line, with its top-level commands listed by task.
fn cli() -> clap::Command {
    let command = Cli::command();
    let width = command
        .get_subcommands()
        .map(|subcommand| subcommand.get_name().len())
        .max()
        .unwrap_or(0);
    let mut groups = String::new();
    for (heading, names) in COMMAND_GROUPS {
        groups.push_str(&format!("{heading}:\n"));
        for name in *names {
            let about = command
                .find_subcommand(name)
                .and_then(|subcommand| subcommand.get_about())
                .map(|about| about.to_string())
                .unwrap_or_default();
            groups.push_str(&format!("  {name:<width$}  {about}\n"));
        }
        groups.push('\n');
    }
    command
        .help_template(format!(
            "{{about-with-newline}}\n{{usage-heading}} {{usage}}\n\n{groups}\
             Options:\n{{options}}{{after-help}}"
        ))
        .after_help(TOP_LEVEL_EXAMPLES)
}

/// How a command ended. `main` maps each outcome to the exit status in the
/// table in `docs/reference/exit-status.md`; the argument parser exits with
/// status 2 for usage errors.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Exit {
    /// The command succeeded, and any check it ran found nothing.
    Ok,
    /// The command failed.
    Error,
    /// A check found something: updates are available, verification found
    /// problems, pins are stale, configuration differs, or nothing matched.
    Found,
    /// `cps develop` exits with the status of the command it ran.
    Child(u8),
}

/// The user declined a confirmation prompt.
#[derive(Debug)]
struct Canceled;

impl std::fmt::Display for Canceled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("canceled")
    }
}

impl std::error::Error for Canceled {}

const EXIT_OK: u8 = 0;
const EXIT_ERROR: u8 = 1;
const EXIT_USAGE: u8 = 2;
const EXIT_FOUND: u8 = 3;
const EXIT_CANCELED: u8 = 4;

/// Reject option combinations that clap's per-argument rules cannot express.
fn check_usage(command: &Command) -> Result<(), clap::Error> {
    if let Command::Change(change::ChangeCommand::Install {
        change,
        git: Some(_),
        ..
    }) = command
        && change.plan.dry_run
        && change.plan.save_plan.is_some()
    {
        // A dry run never builds the commit, so there is no plan to save.
        return Err(Cli::command().error(
            clap::error::ErrorKind::ArgumentConflict,
            "--save-plan needs a built Git commit, so it cannot be combined with --git and --dry-run",
        ));
    }
    Ok(())
}

impl Command {
    /// Whether this command only inspects state and writes to stdout.
    ///
    /// A closed pipe (`EPIPE`) is a normal early stop for read-only commands
    /// (for example `cps contents ... | head -0`), whereas mutating commands
    /// must surface write failures rather than reporting success.
    fn is_read_only(&self) -> bool {
        matches!(
            self,
            Self::Query(_)
                | Self::Transaction(
                    transaction::TransactionCommand::Status { .. }
                        | transaction::TransactionCommand::History { .. }
                )
                | Self::Facet {
                    command: config::FacetCommand::List { .. }
                }
                | Self::Variant {
                    command: config::VariantCommand::List { .. }
                }
                | Self::Mediator {
                    command: config::MediatorCommand::List { .. }
                }
                | Self::Config {
                    command: config::ConfigCommand::List { .. }
                        | config::ConfigCommand::Status { .. }
                        | config::ConfigCommand::Diff { .. }
                }
                | Self::Trigger {
                    command: config::TriggerCommand::List { .. }
                }
                | Self::Publisher {
                    command: publisher::PublisherCommand::List { .. }
                        | publisher::PublisherCommand::Mirror {
                            command: publisher::MirrorCommand::List { .. }
                        }
                }
                | Self::Image {
                    command: boot::ImageCommand::Diff { .. }
                        | boot::ImageCommand::Lock { export: None, .. }
                }
                | Self::Boot {
                    command: boot::BootCommand::List { .. }
                }
                | Self::Tree {
                    command: tree::TreeCommand::Check { .. }
                        | tree::TreeCommand::Lint { .. }
                        | tree::TreeCommand::CheckUpdates { .. }
                }
        )
    }
}

fn is_broken_pipe(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io_error| io_error.kind() == std::io::ErrorKind::BrokenPipe)
            || cause
                .downcast_ref::<serde_json::Error>()
                .and_then(serde_json::Error::io_error_kind)
                == Some(std::io::ErrorKind::BrokenPipe)
    })
}

pub fn main() -> ExitCode {
    let parsed = Cli::from_arg_matches(&cli().get_matches())
        .and_then(|cli| check_usage(&cli.command).map(|()| cli));
    let command = match parsed {
        Ok(cli) => cli.command,
        Err(error) => {
            // Help and version output is not a usage error.
            let _ = error.print();
            return ExitCode::from(if error.use_stderr() {
                EXIT_USAGE
            } else {
                EXIT_OK
            });
        }
    };
    let read_only = command.is_read_only();
    ExitCode::from(match run(command) {
        Ok(Exit::Ok) => EXIT_OK,
        Ok(Exit::Error) => EXIT_ERROR,
        Ok(Exit::Found) => EXIT_FOUND,
        Ok(Exit::Child(code)) => code,
        Err(error) if error.is::<Canceled>() => {
            println!("Canceled.");
            EXIT_CANCELED
        }
        Err(error) if read_only && is_broken_pipe(&error) => EXIT_OK,
        Err(error) => {
            eprintln!("cps: {error:#}");
            EXIT_ERROR
        }
    })
}
