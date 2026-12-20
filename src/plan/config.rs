use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    path::Path,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use super::{ConfigMove, Write, config_update_prefix, paths::config_name, stage_config};
use crate::{
    image::{DormantConfig, Image, Installed, Managed, Settings, State, root::Root},
    model::{Node, copy_payload, validate_path},
    verify::manifest_paths,
};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ConfigChoice {
    Local,
    Vendor,
}

#[derive(Debug, serde::Serialize)]
pub(crate) struct ConfigUpdate {
    pub path: String,
    pub revision: u64,
    pub vendor_copy: String,
    pub vendor_available: bool,
}

pub(crate) fn list_config_updates(root: &Path) -> Result<Vec<ConfigUpdate>> {
    let image = Image::open_query(root)?;
    image.require_clean()?;
    let state = image.state()?;
    let paths = manifest_paths(&state)?;
    ensure!(
        paths == state.paths,
        "path ownership index differs from installed manifests"
    );
    Ok(updates(&state.settings, &paths)?
        .into_iter()
        .map(|(path, revision)| {
            let vendor_copy = vendor_copy(revision, &path);
            let vendor_available = image
                .root
                .inspect(&vendor_copy)
                .is_ok_and(|observed| observed.as_ref() == Some(&paths[&path].node));
            ConfigUpdate {
                path,
                revision,
                vendor_copy,
                vendor_available,
            }
        })
        .collect())
}

/// How a preserved configuration file compares with the default that its
/// verified package manifest declares.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ConfigState {
    Unchanged,
    /// Its contents, type, mode, owner, or group differ.
    Modified,
    Deleted,
    /// CPS could not inspect it.
    Unreadable,
}

impl ConfigState {
    /// The name that JSON output uses too.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Unchanged => "unchanged",
            Self::Modified => "modified",
            Self::Deleted => "deleted",
            Self::Unreadable => "unreadable",
        }
    }
}

/// The state of one preserved configuration path, as `config status` prints it.
#[derive(Debug, Serialize)]
pub(crate) struct ConfigStatus {
    pub path: String,
    pub state: ConfigState,
    /// The installed packages that manage the path.
    pub packages: Vec<String>,
    /// Whether a vendor copy awaits `config resolve`.
    pub update_pending: bool,
    /// Why an unreadable path could not be inspected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Compare every preserved configuration path of the installed packages with
/// its packaged default, whether or not a vendor update is pending. Paths
/// that no package manages are out of scope.
pub(crate) fn config_status(root: &Path) -> Result<Vec<ConfigStatus>> {
    let image = Image::open_query(root)?;
    image.require_clean()?;
    let state = image.state()?;
    let paths = manifest_paths(&state)?;
    ensure!(
        paths == state.paths,
        "path ownership index differs from installed manifests"
    );
    let pending = updates(&state.settings, &paths)?;
    Ok(paths
        .iter()
        .filter(|(_, managed)| managed.preserve)
        .map(|(path, managed)| {
            let (state, error) = match image.root.inspect(path) {
                Ok(None) => (ConfigState::Deleted, None),
                Ok(Some(node)) if node == managed.node => (ConfigState::Unchanged, None),
                Ok(Some(_)) => (ConfigState::Modified, None),
                Err(error) => (ConfigState::Unreadable, Some(format!("{error:#}"))),
            };
            ConfigStatus {
                path: path.clone(),
                state,
                packages: managed.owners.iter().cloned().collect(),
                update_pending: pending.contains_key(path),
                error,
            }
        })
        .collect())
}

/// Copy the local and verified vendor inputs for a pending configuration diff.
/// Both outputs must be empty and the vendor output must be readable for hashing.
pub(crate) fn config_diff_inputs(
    root: &Path,
    path: &str,
    local: &mut File,
    vendor: &mut File,
) -> Result<()> {
    let path = path.strip_prefix('/').unwrap_or(path);
    validate_path(path)?;
    let image = Image::open_query(root)?;
    image.require_clean()?;
    let state = image.state()?;
    image.verify_catalog_archives(&state)?;
    let paths = manifest_paths(&state)?;
    ensure!(
        paths == state.paths,
        "path ownership index differs from installed manifests"
    );
    let revision = updates(&state.settings, &paths)?
        .get(path)
        .copied()
        .with_context(|| format!("no pending configuration update for {path}"))?;
    let copy = vendor_copy(revision, path);
    copy_payload(&image.root.file(&copy)?, &paths[path].node, vendor)
        .with_context(|| format!("checking staged vendor configuration {copy}"))?;
    if let Some(entry) = image.root.regular_entry(path)? {
        std::io::copy(&mut File::open(Root::fd_path(&entry))?, local)?;
    } else {
        ensure!(
            image.root.inspect(path)?.is_none(),
            "unexpected file type at {path}"
        );
    }
    Ok(())
}

/// Copy the current file at `path` and its `saved` copy from an earlier
/// `/etc` merge, as `config diff` compares them. Both are read beneath the
/// image root: a symbolic link is compared by its target and never
/// followed, so an offline image cannot show a host file, and a missing
/// file reads as empty.
pub(crate) fn saved_diff_inputs(
    root: &Path,
    path: &str,
    saved: &str,
    current_output: &mut File,
    saved_output: &mut File,
) -> Result<()> {
    let root = Root::open(root)?;
    copy_beneath(&root, path, current_output)?;
    copy_beneath(&root, saved, saved_output)
}

fn copy_beneath(root: &Root, path: &str, output: &mut File) -> Result<()> {
    if let Some(entry) = root.regular_entry(path)? {
        std::io::copy(&mut File::open(Root::fd_path(&entry))?, output)?;
        return Ok(());
    }
    match root.inspect(path)? {
        None => Ok(()),
        Some(Node::Symlink { target, .. }) => {
            std::io::Write::write_all(output, format!("symbolic link to {target}\n").as_bytes())?;
            Ok(())
        }
        Some(_) => anyhow::bail!("unexpected file type at {path}"),
    }
}

pub(super) fn resolve(
    root: &Root,
    settings: &mut Settings,
    paths: &BTreeMap<String, Managed>,
    path: &str,
    choice: ConfigChoice,
) -> Result<(u64, Write)> {
    root.offline_path()?;
    validate_path(path)?;
    let vendor = paths
        .get(path)
        .filter(|file| file.preserve)
        .with_context(|| format!("no managed preserved configuration at {path}"))?;
    let mut updates = updates(settings, paths)?;
    let revision = updates
        .remove(path)
        .with_context(|| format!("no pending configuration update for {path}"))?;
    let before = root.inspect(path)?;
    ensure!(
        matches!(
            before,
            None | Some(Node::File {
                capabilities: None,
                ..
            })
        ),
        "unexpected file type or capabilities on local configuration {path}"
    );
    let after = match choice {
        ConfigChoice::Local => before.clone(),
        ConfigChoice::Vendor => {
            let copy = vendor_copy(revision, path);
            ensure!(
                root.inspect(&copy)?.as_ref() == Some(&vendor.node),
                "staged vendor configuration {copy} differs from its installed manifest"
            );
            Some(vendor.node.clone())
        }
    };
    settings.config_updates = updates;
    Ok((
        revision,
        Write {
            path: path.to_owned(),
            before,
            after,
            detach: false,
            local_config: false,
            config_move: None,
        },
    ))
}

pub(super) fn file_metadata(node: &Node) -> Option<(u32, &str, &str)> {
    match node {
        Node::File {
            mode, owner, group, ..
        } => Some((*mode, owner, group)),
        _ => None,
    }
}

pub(super) fn with_vendor_metadata(local: &Node, vendor: &Node) -> Option<Node> {
    if file_metadata(local) == file_metadata(vendor) {
        return None;
    }
    local_contents(local, vendor)
}

fn local_contents(local: &Node, vendor: &Node) -> Option<Node> {
    let Node::File {
        sha256,
        size,
        capabilities: None,
        ..
    } = local
    else {
        return None;
    };
    let (mode, owner, group) = file_metadata(vendor)?;
    Some(Node::File {
        sha256: sha256.clone(),
        size: *size,
        mode,
        owner: owner.to_owned(),
        group: group.to_owned(),
        capabilities: None,
    })
}

pub(super) fn moves(
    state: &State,
    installed: &BTreeMap<String, Installed>,
    paths: &BTreeMap<String, Managed>,
) -> Result<BTreeMap<String, String>> {
    if !state
        .paths
        .values()
        .chain(paths.values())
        .any(|file| file.original_name.is_some())
    {
        return Ok(BTreeMap::new());
    }
    ensure!(
        manifest_paths(state)? == state.paths,
        "path ownership index differs from installed manifests"
    );
    let before = configuration_paths(&state.installed, &state.paths);
    let mut moves = BTreeMap::new();
    for (identity, to) in configuration_paths(installed, paths) {
        let Some(from) = before.get(&identity).copied().filter(|from| *from != to) else {
            continue;
        };
        ensure!(
            !state.paths.contains_key(to) && !paths.contains_key(from),
            "cannot move configuration from {from} to {to}: a package still claims the source or already claims the destination"
        );
        moves.insert(to.to_owned(), from.to_owned());
    }
    Ok(moves)
}

fn configuration_paths<'a>(
    installed: &'a BTreeMap<String, Installed>,
    paths: &'a BTreeMap<String, Managed>,
) -> BTreeMap<(&'a str, String), &'a str> {
    paths
        .iter()
        .filter(|(_, file)| file.preserve)
        .map(|(path, file)| (identity(installed, path, file), path.as_str()))
        .collect()
}

fn identity<'a>(
    installed: &'a BTreeMap<String, Installed>,
    path: &str,
    file: &Managed,
) -> (&'a str, String) {
    let owner = file.owners.first().expect("preserved file has an owner");
    let publisher = &installed[owner].published.manifest.publisher;
    (
        publisher,
        config_name(owner, path, file.original_name.as_deref()),
    )
}

pub(super) fn remember_unowned(
    installed: &BTreeMap<String, Installed>,
    settings: &mut Settings,
    path: &str,
    old: &Managed,
    local: Option<Node>,
    pending_revision: Option<u64>,
    retained: bool,
) -> Result<()> {
    ensure!(
        matches!(
            local,
            None | Some(Node::File {
                capabilities: None,
                ..
            })
        ),
        "unexpected file type or capabilities on local configuration {path}"
    );
    let (publisher, identity) = identity(installed, path, old);
    settings.dormant_configs.insert(
        path.to_owned(),
        DormantConfig {
            publisher: publisher.to_owned(),
            identity,
            vendor: old.node.clone(),
            local,
            pending_revision,
            retained,
        },
    );
    Ok(())
}

pub(super) fn reclaim_disabled(
    root: &Root,
    state: &mut State,
    revision: u64,
    installed: &BTreeMap<String, Installed>,
    paths: &BTreeMap<String, Managed>,
    writes: &mut BTreeMap<String, Write>,
) -> Result<BTreeMap<String, String>> {
    let records = std::mem::take(&mut state.settings.dormant_configs);
    let mut restored = BTreeMap::new();
    if records.is_empty() {
        return Ok(restored);
    }
    let targets = configuration_paths(installed, paths);
    for (from, record) in records {
        let Some(&to) = targets.get(&(record.publisher.as_str(), record.identity.clone())) else {
            state.settings.dormant_configs.insert(from, record);
            continue;
        };
        ensure!(
            !state.paths.contains_key(to) && (from == to || !paths.contains_key(&from)),
            "cannot reclaim disabled configuration from {from} at {to}: another action owns the path"
        );
        let observed = root.inspect(&from)?;
        if observed.is_none() && record.local.is_some() {
            // The administrator cleared the saved file. Install the newly
            // selected vendor action through the ordinary path checks.
            continue;
        }
        if record.retained {
            ensure!(
                matches!(
                    observed,
                    Some(Node::File {
                        capabilities: None,
                        ..
                    })
                ),
                "unexpected file type or capabilities on retained configuration {from}"
            );
        } else {
            ensure!(
                observed == record.local,
                "disabled configuration changed at {from}"
            );
        }
        let target = &paths[to];
        if from != to {
            plan_move(
                root,
                &mut state.settings,
                revision,
                (&from, &record.vendor),
                (to, target),
                writes,
            )?;
            ensure!(
                writes[&from].before == observed,
                "configuration changed while planning a move from {from}"
            );
        } else {
            if target.node != record.vendor {
                stage_config(
                    root,
                    &mut state.settings,
                    revision,
                    to,
                    &target.node,
                    writes,
                )?;
            } else if let Some(revision) = record.pending_revision {
                state
                    .settings
                    .config_updates
                    .insert(to.to_owned(), revision);
            }
            let replacement = observed
                .as_ref()
                .and_then(|local| with_vendor_metadata(local, &target.node));
            let local_config = replacement.is_some();
            writes.insert(
                to.to_owned(),
                Write {
                    path: to.to_owned(),
                    before: observed.clone(),
                    after: replacement.or(observed),
                    detach: false,
                    local_config,
                    config_move: None,
                },
            );
        }
        restored.insert(to.to_owned(), from);
    }
    Ok(restored)
}

pub(super) fn retain_disabled(
    settings: &mut Settings,
    installed: &BTreeMap<String, Installed>,
    paths: &BTreeMap<String, Managed>,
) {
    if settings.dormant_configs.is_empty() {
        return;
    }
    let arch = settings.arch.as_str();
    let identities = installed
        .iter()
        .flat_map(|(name, package)| {
            let manifest = &package.published.manifest;
            manifest
                .action
                .iter()
                .filter(move |action| {
                    action.preserve()
                        && action
                            .selectors()
                            .arch()
                            .is_none_or(|target| target == arch)
                })
                .map(move |action| {
                    (
                        manifest.publisher.as_str(),
                        config_name(name, action.path(), action.original_name()),
                    )
                })
        })
        .collect::<BTreeSet<_>>();
    settings.dormant_configs.retain(|path, record| {
        !paths.contains_key(path)
            && (record.retained
                || identities.contains(&(record.publisher.as_str(), record.identity.clone())))
    });
}

pub(super) fn plan_move(
    root: &Root,
    settings: &mut Settings,
    revision: u64,
    (from, old): (&str, &Node),
    (to, target): (&str, &Managed),
    writes: &mut BTreeMap<String, Write>,
) -> Result<()> {
    ensure!(
        root.inspect(to)?.is_none(),
        "unmanaged path already exists at {to}"
    );
    let observed = root.inspect(from)?;
    ensure!(
        matches!(
            observed,
            None | Some(Node::File {
                capabilities: None,
                ..
            })
        ),
        "unexpected file type or capabilities on local configuration {from}"
    );
    settings.config_updates.remove(from);
    let (after, local) = if observed.as_ref() == Some(old) {
        (Some(target.node.clone()), None)
    } else {
        stage_config(root, settings, revision, to, &target.node, writes)?;
        let after = observed.as_ref().map(|local| {
            local_contents(local, &target.node).expect("preserved configuration is a regular file")
        });
        (after, observed.clone())
    };
    writes.insert(
        to.to_owned(),
        Write {
            path: to.to_owned(),
            before: None,
            after,
            detach: false,
            local_config: false,
            config_move: Some(ConfigMove {
                from: from.to_owned(),
                local,
            }),
        },
    );
    writes.insert(
        from.to_owned(),
        Write {
            path: from.to_owned(),
            before: observed,
            after: None,
            detach: false,
            local_config: false,
            config_move: None,
        },
    );
    Ok(())
}

pub(super) fn updates(
    settings: &Settings,
    paths: &BTreeMap<String, Managed>,
) -> Result<BTreeMap<String, u64>> {
    for (path, revision) in &settings.config_updates {
        validate_path(path)?;
        ensure!(
            paths.get(path).is_some_and(|file| file.preserve)
                && (1..=settings.revision).contains(revision),
            "invalid pending configuration update for {path}"
        );
    }
    Ok(settings.config_updates.clone())
}

pub(super) fn vendor_copy(revision: u64, path: &str) -> String {
    format!("{}{path}", config_update_prefix(revision))
}
