use crate::{system, triggers::Sandbox};
use anyhow::{Context, Result};
use clap::Args;
use std::path::PathBuf;

/// An image to read: the running system unless `--root` names another.
#[derive(Args)]
pub(super) struct Image {
    /// Image root (default: the running system)
    #[arg(long, value_name = "IMAGE", default_value = "/")]
    pub(super) root: PathBuf,
}

/// The running system, or an offline image named by `--root`.
#[derive(Args)]
pub(super) struct Target {
    /// Operate on this offline image instead of the running system
    #[arg(long, value_name = "IMAGE")]
    pub(super) root: Option<PathBuf>,
    /// Distribution configuration of the running system
    #[arg(long, default_value = system::CONFIG, conflicts_with = "root")]
    pub(super) config: PathBuf,
}

/// How an offline image's trigger handlers are confined.
#[derive(Args)]
pub(super) struct TriggerSandbox {
    /// Confine trigger handlers with Bubblewrap, or with chroot and Landlock for a caller that
    /// cannot create namespaces or mounts
    #[arg(
        id = "trigger-sandbox",
        long = "trigger-sandbox",
        value_name = "MECHANISM",
        value_enum,
        default_value_t,
        requires = "root"
    )]
    pub(super) sandbox: Sandbox,
}

/// A path from a non-empty environment variable.
pub(super) fn env_path(variable: &str) -> Option<PathBuf> {
    std::env::var_os(variable)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// The path an option gives, or else the one its environment variable names.
pub(super) fn or_env(value: Option<PathBuf>, flag: &str, variable: &str) -> Result<PathBuf> {
    value
        .or_else(|| env_path(variable))
        .with_context(|| format!("pass {flag} or set {variable}"))
}

pub(super) fn parse_repository(value: &str) -> std::result::Result<(String, PathBuf), String> {
    let (publisher, path) = value.split_once('=').ok_or("expected PUBLISHER=PATH")?;
    if publisher.is_empty() || path.is_empty() {
        return Err("publisher and repository path are required".to_owned());
    }
    Ok((publisher.to_owned(), path.into()))
}
