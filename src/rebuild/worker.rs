//! Runs a rebuild without root: as the calling user, or as the `cps-build`
//! account when CPS runs as root.

use std::{
    fs::{self, File},
    os::unix::{
        fs::{MetadataExt, PermissionsExt, chown},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use anyhow::{Context, Result, ensure};
use rustix::process::geteuid;

use crate::{
    BuildSettings, BuildToolchain, BuildWorker, SourceLayout, build::build as build_recipe,
    image::accounts::Accounts, kdl_format::build::read_toolchain_config,
};

/// The account that builds when CPS runs as root. The cps package creates it
/// with sysusers.d.
const BUILD_ACCOUNT: &str = "cps-build";

/// Build `recipe` offline from fetched inputs, and return the bundle, a
/// directory in `work` that only the caller can replace.
pub(super) fn build(work: &Path, recipe: &Path, config: &Path, sources: &Path) -> Result<PathBuf> {
    let bundle = work.join("bundle");
    if !geteuid().is_root() {
        build_recipe(
            recipe,
            BuildToolchain::Config(config),
            BuildSettings {
                sources,
                output: &bundle,
                check_reproducible: false,
                builder_signing_key: None,
            },
            SourceLayout::Cache,
            &BuildWorker::default(),
            &std::collections::BTreeMap::new(),
        )?;
        return Ok(bundle);
    }
    let (uid, gid) = Accounts::new(File::open("/")?)
        .ids(BUILD_ACCOUNT, BUILD_ACCOUNT)
        .context(
            "root builds as the cps-build account, which the cps package's sysusers.d creates",
        )?;
    ensure!(
        uid != 0 && gid != 0,
        "the {BUILD_ACCOUNT} account must not be root"
    );
    share(work)?;
    share(sources)?;
    for publisher in read_toolchain_config(config)?.values() {
        // A repository CPS synced for this build, not one the image names.
        if publisher.repository.join(".tuf").try_exists()? {
            share(&publisher.repository)?;
        }
    }
    let directory = work.join("worker");
    fs::create_dir(&directory)?;
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
    chown(&directory, Some(uid), Some(gid))?;
    let status = Command::new(std::env::current_exe()?)
        .uid(uid)
        .gid(gid)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &directory)
        .env("TMPDIR", &directory)
        .current_dir(&directory)
        .stdin(Stdio::null())
        // It names the bundle's temporary path. The log goes to stderr.
        .stdout(Stdio::null())
        .args(["build", "--toolchain-config"])
        .arg(config)
        .arg("--source-cache")
        .arg(sources)
        .arg("--output")
        .arg(directory.join("bundle"))
        .arg(recipe)
        .status()?;
    ensure!(status.success(), "the build failed with {status}");
    // Take the output from the build account before anything reads it. What
    // is inside is still untrusted, and is only read without following links.
    fs::rename(directory.join("bundle"), &bundle)?;
    ensure!(
        bundle.symlink_metadata()?.is_dir(),
        "the build output is not a directory"
    );
    Ok(bundle)
}

/// Let the build account read a tree of root's, apart from TUF state.
fn share(path: &Path) -> Result<()> {
    let info = path.symlink_metadata()?;
    let readable = if info.is_dir() {
        0o755
    } else if info.is_file() {
        0o444
    } else {
        return Ok(());
    };
    if info.mode() & readable != readable {
        fs::set_permissions(path, fs::Permissions::from_mode(info.mode() | readable))?;
    }
    if info.is_dir() {
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            if entry.file_name() != ".tuf" {
                share(&entry.path())?;
            }
        }
    }
    Ok(())
}
