mod services;
mod tmpfiles;

pub(crate) use services::{
    LiveJobs, LiveServices, arm_finalize_service, arm_staged_handover, has_active_user_sessions,
    request_reboot, request_staged_handover, require_boot_health, require_luo_systemd,
    restart_restage_timer, service_name, stop_restage_timer,
};
pub(crate) use tmpfiles::validate_tmpfiles;
use tmpfiles::{filter_tmpfiles, tmpfiles_locations};

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{Seek, Write as _},
    path::Path,
    process::{Command, Stdio},
};

use anyhow::{Context, Result, bail, ensure};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};

use crate::{
    image::{Installed, Managed, State, root::Root},
    model::Node,
    plan::Write,
};

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(
    tag = "kind",
    content = "name",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub(crate) enum Action {
    Sysusers(String),
    Tmpfiles(String),
    Preset(String),
}

impl Action {
    pub(crate) fn kind(&self) -> &str {
        match self {
            Self::Sysusers(_) => "sysusers",
            Self::Tmpfiles(_) => "tmpfiles",
            Self::Preset(_) => "preset",
        }
    }

    pub(crate) fn name(&self) -> &str {
        match self {
            Self::Sysusers(name) | Self::Tmpfiles(name) | Self::Preset(name) => name,
        }
    }

    pub(crate) fn path(&self) -> String {
        let directory = match self {
            Self::Sysusers(_) => "usr/lib/sysusers.d",
            Self::Tmpfiles(_) => "usr/lib/tmpfiles.d",
            Self::Preset(_) => "usr/lib/systemd/system",
        };
        format!("{directory}/{}", self.name())
    }

    pub(crate) fn validate(&self) -> Result<()> {
        let name = self.name();
        let valid_suffix = match self {
            Self::Sysusers(_) | Self::Tmpfiles(_) => name.ends_with(".conf"),
            Self::Preset(_) => name.rsplit_once('.').is_some_and(|(_, suffix)| {
                matches!(
                    suffix,
                    "service"
                        | "socket"
                        | "timer"
                        | "path"
                        | "target"
                        | "mount"
                        | "automount"
                        | "swap"
                        | "slice"
                )
            }),
        };
        ensure!(
            name.len() <= 255
                && valid_suffix
                && name.starts_with(|c: char| c.is_ascii_alphanumeric())
                && name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c)),
            "invalid {} name {name:?}",
            self.kind()
        );
        Ok(())
    }
}

pub(crate) fn plan_actions(
    state: &State,
    installed: &BTreeMap<String, Installed>,
    paths: &BTreeMap<String, Managed>,
) -> Vec<Action> {
    let previous = active_actions(&state.installed, &state.paths);
    let next = active_actions(installed, paths);
    next.iter()
        .filter_map(|(&action, &input)| {
            let changed = match action {
                Action::Preset(_) => !state.paths.contains_key(&action.path()),
                _ => previous.get(action) != Some(&input),
            };
            changed.then(|| action.clone())
        })
        .collect()
}

fn active_actions<'a>(
    installed: &'a BTreeMap<String, Installed>,
    paths: &'a BTreeMap<String, Managed>,
) -> BTreeMap<&'a Action, &'a Node> {
    let mut actions = BTreeMap::new();
    for (name, package) in installed {
        for action in &package.published.manifest.systemd {
            if let Some(file) = paths.get(&action.path())
                && file.owners.contains(name)
            {
                actions.insert(action, &file.node);
            }
        }
    }
    actions
}

/// Create the accounts that a sysusers.d file declares before CPS writes it,
/// so files that name those accounts can get their IDs. `contents` is the
/// file's verified payload, which replaces the file at its vendor path as
/// systemd-sysusers reads every configuration, so administrator overrides
/// keep their priority. The usual sysusers action still runs after the
/// files are written.
pub(crate) fn create_accounts(
    path: &Path,
    action: &Action,
    contents: fs::File,
    live: bool,
) -> Result<()> {
    ensure!(
        matches!(action, Action::Sysusers(_)),
        "expected a sysusers action"
    );
    action.validate()?;
    let mut replace = std::ffi::OsString::from("--replace=/");
    replace.push(action.path());
    run_tool(
        command("systemd-sysusers", path)
            .arg(replace)
            .arg("-")
            .stdin(Stdio::from(contents)),
        "sysusers",
        live,
    )
}

/// Create every account that the image's sysusers.d configuration declares.
pub(crate) fn create_all_accounts(path: &Path, live: bool) -> Result<()> {
    run_tool(&mut command("systemd-sysusers", path), "sysusers", live)
}

pub(crate) fn run(
    root: &Root,
    path: &Path,
    actions: &[Action],
    state: &State,
    live: bool,
) -> Result<()> {
    let runtime = live.then(|| Root::open(Path::new("/run"))).transpose()?;
    let mut sysusers = Vec::new();
    let mut presets = Vec::new();
    let state_path = crate::image::STATE_DIRECTORY;
    let mut configs = String::new();
    for action in actions {
        action.validate()?;
        let vendor_path = action.path();
        let input = state
            .paths
            .get(&vendor_path)
            .context("missing planned systemd input")?;
        ensure!(
            root.inspect(&vendor_path)?.as_ref() == Some(&input.node),
            "systemd input differs from its manifest at {vendor_path}"
        );
        match action {
            Action::Sysusers(name) => sysusers.push(name),
            Action::Tmpfiles(name) => {
                if let Some(bytes) = tmpfiles_config(root, runtime.as_ref(), name)? {
                    validate_tmpfiles(&bytes).with_context(|| format!("validating {name}"))?;
                    configs.push_str(std::str::from_utf8(&bytes)?);
                    configs.push('\n');
                }
            }
            Action::Preset(unit) => {
                // Administrator unit overrides, including masks, take priority.
                if !unit_overridden(root, runtime.as_ref(), unit)? {
                    presets.push(unit);
                }
            }
        }
    }

    if !sysusers.is_empty() {
        run_tool(
            command("systemd-sysusers", path).arg("--").args(sysusers),
            "sysusers",
            live,
        )?;
    }
    let configs = filter_tmpfiles(root, &configs, live)?;
    if !configs.is_empty() {
        let mut rules = tempfile::tempfile_in(path.join(state_path).join("stage"))?;
        rules.write_all(configs.as_bytes())?;
        rules.rewind()?;
        let mut tool = command("systemd-tmpfiles", path);
        if live {
            tool.args([
                "--exclude-prefix=/dev",
                "--exclude-prefix=/proc",
                "--exclude-prefix=/sys",
            ]);
        } else {
            // An inactive root leaves /var empty: in a boot environment it
            // is the mount point of the /var that every environment shares,
            // and systemd-tmpfiles-setup.service creates these paths there
            // at boot, like the paths under /dev, /proc, /run and /sys.
            // These prefixes match the text of a rule; filter_tmpfiles has
            // already dropped the rules that reach them through a symlink.
            tool.args(["-E", "--exclude-prefix=/var"]);
        }
        run_tool(
            tool.arg("--create")
                .arg(format!("--exclude-prefix=/{state_path}"))
                .args(["--", "-"])
                .stdin(Stdio::from(rules)),
            "tmpfiles",
            live,
        )?;
    }
    if !presets.is_empty() {
        run_tool(
            command("systemctl", path)
                .args(["--no-reload", "--preset-mode=enable-only", "preset", "--"])
                .args(presets),
            "presets",
            live,
        )?;
    }
    root.sync()?;
    Ok(())
}

/// The local state that the active systemd actions of an inactive root write,
/// which pristine verification accepts like trigger outputs.
#[derive(Debug, Default)]
pub(crate) struct ActionOutputs {
    /// Exact paths: the account databases, and what tmpfiles rules create
    /// and the directories above them.
    paths: BTreeSet<String>,
    /// Trees that tmpfiles copies.
    trees: Vec<String>,
    /// Whether presets are active, so enablement links are expected.
    presets: bool,
}

impl ActionOutputs {
    pub(crate) fn of(root: &Root, state: &State) -> Result<Self> {
        let mut outputs = Self::default();
        let mut configs = String::new();
        for action in active_actions(&state.installed, &state.paths).into_keys() {
            match action {
                Action::Sysusers(_) => {
                    for database in ["passwd", "group", "shadow", "gshadow"] {
                        outputs.paths.insert(format!("etc/{database}"));
                        outputs.paths.insert(format!("etc/{database}-"));
                    }
                    outputs.paths.insert("etc/.pwd.lock".to_owned());
                }
                Action::Tmpfiles(name) => {
                    if let Some(bytes) = tmpfiles_config(root, None, name)? {
                        configs.push_str(std::str::from_utf8(&bytes)?);
                        configs.push('\n');
                    }
                }
                Action::Preset(_) => outputs.presets = true,
            }
        }
        for (kind, location) in tmpfiles_locations(root, &configs, false)? {
            let path = location.join("/");
            for (index, _) in path.match_indices('/') {
                outputs.paths.insert(path[..index].to_owned());
            }
            if kind.starts_with('C') {
                outputs.trees.push(path.clone());
            }
            outputs.paths.insert(path);
        }
        Ok(outputs)
    }

    /// Whether an action wrote this unmanaged path. The entries of a
    /// directory that an action creates still need an owner of their own.
    pub(crate) fn covers(&self, path: &str, entry: &fs::File, kind: rustix::fs::FileType) -> bool {
        use rustix::fs::FileType;
        let in_tree = |tree: &String| {
            path.strip_prefix(tree.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
        };
        if self.paths.contains(path) || self.trees.iter().any(in_tree) {
            return true;
        }
        if !self.presets {
            return false;
        }
        let units = "etc/systemd/system";
        let unit = path
            .strip_prefix(units)
            .and_then(|rest| rest.strip_prefix('/'));
        match (kind, unit) {
            (FileType::Directory, _) if path == "etc/systemd" || path == units => true,
            (FileType::Directory, Some(unit))
                if !unit.contains('/')
                    && [".wants", ".requires", ".upholds"]
                        .iter()
                        .any(|suffix| unit.ends_with(suffix)) =>
            {
                true
            }
            // `systemctl preset` links each enabled unit and alias to its
            // vendor unit by absolute path.
            (FileType::Symlink, Some(_)) => rustix::fs::readlinkat(entry, "", Vec::new())
                .ok()
                .and_then(|target| target.into_string().ok())
                .and_then(|target| {
                    target
                        .strip_prefix("/usr/lib/systemd/system/")
                        .map(|name| !name.is_empty() && !name.contains('/'))
                })
                .unwrap_or(false),
            _ => false,
        }
    }
}

fn unit_overridden(root: &Root, runtime: Option<&Root>, unit: &str) -> Result<bool> {
    for directory in ["etc", "run", "usr/local/lib"] {
        let (tree, prefix) = if directory == "run"
            && let Some(runtime) = runtime
        {
            (runtime, String::new())
        } else {
            (root, format!("{directory}/"))
        };
        if tree
            .inspect(&format!("{prefix}systemd/system/{unit}"))?
            .is_some()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn tmpfiles_config(root: &Root, runtime: Option<&Root>, name: &str) -> Result<Option<Vec<u8>>> {
    // Read and validate the exact bytes given to tmpfiles. A target-local
    // replacement or mask takes precedence over the packaged configuration.
    for directory in ["etc", "run", "usr/local/lib", "usr/lib"] {
        let (tree, prefix) = if directory == "run"
            && let Some(runtime) = runtime
        {
            (runtime, String::new())
        } else {
            (root, format!("{directory}/"))
        };
        let path = format!("{prefix}tmpfiles.d/{name}");
        match tree.inspect(&path)? {
            None => {}
            Some(Node::Symlink { target, .. }) if target == "/dev/null" => return Ok(None),
            Some(Node::File { .. }) => return Ok(Some(tree.read_file(&path)?)),
            Some(_) => bail!("invalid tmpfiles configuration at {path}"),
        }
    }
    bail!("missing tmpfiles configuration {name}")
}

/// Discard links to retired vendor units.
pub(crate) fn clean_enablement(
    root: &Root,
    writes: &[Write],
    paths: &BTreeMap<String, Managed>,
) -> Result<()> {
    let targets = writes
        .iter()
        .filter(|write| {
            write.after.is_none() && write.before.as_ref().is_some_and(|node| !node.is_dir())
        })
        .filter_map(|write| {
            let name = write.path.strip_prefix("usr/lib/systemd/system/")?;
            let preset = Action::Preset(name.to_owned());
            preset.validate().ok().map(|()| format!("/{}", write.path))
        })
        .collect::<BTreeSet<_>>();
    if targets.is_empty() {
        return Ok(());
    }

    let directory = "etc/systemd/system";
    let units = match root.dir(directory) {
        Ok(units) => units,
        Err(error) if error.downcast_ref::<Errno>() == Some(&Errno::NOENT) => return Ok(()),
        Err(error) => return Err(error).context("opening persistent systemd enablement"),
    };
    let remove_link = |path: &str| -> Result<()> {
        if !paths.contains_key(path)
            && let Some(Node::Symlink { target, .. }) = root.inspect(path)?
            && targets.contains(&target)
        {
            root.remove_file(path)?;
        }
        Ok(())
    };
    for entry in fs::read_dir(Root::fd_path(&units))? {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let path = format!("{directory}/{name}");
        let kind = entry.file_type()?;
        if kind.is_symlink() && !targets.contains(&format!("/usr/lib/systemd/system/{name}")) {
            // A same-name entry here is a local unit override.
            remove_link(&path)?;
        } else if kind.is_dir()
            && [".wants", ".requires", ".upholds"]
                .iter()
                .any(|suffix| name.ends_with(suffix))
        {
            let dependencies = root.dir(&path)?;
            for link in fs::read_dir(Root::fd_path(&dependencies))? {
                let link = link?;
                if link.file_type()?.is_symlink()
                    && let Ok(name) = link.file_name().into_string()
                {
                    remove_link(&format!("{path}/{name}"))?;
                }
            }
        }
    }
    Ok(())
}

fn command(program: &str, root: &Path) -> Command {
    let mut command = Command::new(program);
    let mut argument = std::ffi::OsString::from("--root=");
    argument.push(root);
    command
        .arg(argument)
        .env_clear()
        .env(
            "PATH",
            std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()),
        )
        .env("LC_ALL", "C")
        .stdin(Stdio::null());
    command
}

fn run_tool(command: &mut Command, action: &str, live: bool) -> Result<()> {
    let status = command
        .status()
        .with_context(|| format!("running systemd {action}"))?;
    let phase = if live { "live" } else { "offline" };
    ensure!(
        status.success(),
        "{phase} systemd {action} failed with {status}"
    );
    Ok(())
}
