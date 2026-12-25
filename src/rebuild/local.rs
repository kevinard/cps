//! The local publisher: a signed repository on this machine that only this
//! machine trusts.

use std::{
    fs::{self, File},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use tempfile::TempDir;

use super::LOCAL_PUBLISHER;
use crate::{
    image::root::Root,
    model::{Manifest, PackageSpec},
    repo::{self, PackageInput, PublishRequest, catalog_index},
};

/// The signing key never leaves the machine that trusts it, so an expiry
/// would protect nothing and could only break upgrades.
const NEVER: &str = "9000-01-01T00:00:00Z";

/// The local publisher's directory: its repository and private key.
pub(crate) struct LocalStore(PathBuf);

impl LocalStore {
    /// Open the store, creating its key and trust root the first time.
    pub(crate) fn open(path: PathBuf) -> Result<Self> {
        let parent = path.parent().context("missing publisher directory")?;
        fs::create_dir_all(parent)?;
        if !path.try_exists()? {
            let stage = TempDir::new_in(parent)?;
            let store = Self(stage.path().to_owned());
            fs::write(store.key(), repo::generate_signing_key()?)?;
            fs::set_permissions(store.key(), fs::Permissions::from_mode(0o600))?;
            fs::create_dir(store.repo())?;
            repo::init_trust(&store.repo(), LOCAL_PUBLISHER, &store.key(), Some(NEVER))?;
            // Every user can query the catalog, but only root can read the key.
            fs::set_permissions(stage.path(), fs::Permissions::from_mode(0o755))?;
            File::open(store.key())?.sync_all()?;
            File::open(stage.path())?.sync_all()?;
            fs::rename(stage.keep(), &path)?;
            File::open(parent)?.sync_all()?;
        }
        let store = Self(path);
        ensure!(
            store.key().is_file() && store.trust_root().is_file(),
            "{} is not a local publisher",
            store.0.display()
        );
        Ok(store)
    }

    pub(crate) fn repo(&self) -> PathBuf {
        self.0.join("repo")
    }

    pub(crate) fn trust_root(&self) -> PathBuf {
        repo::trust_root_path(&self.repo(), 1)
    }

    fn key(&self) -> PathBuf {
        self.0.join("private.der")
    }

    /// The number of the next local build, which no published version uses.
    pub(super) fn next_build(&self) -> Result<u64> {
        if !self.repo().join("current").try_exists()? {
            return Ok(1);
        }
        let key = repo::read_trust_root(&self.trust_root())?;
        let index = catalog_index(&self.repo(), LOCAL_PUBLISHER, &key, None)?;
        let mut last = 0;
        for id in index.entries.keys() {
            let version = PackageSpec::parse(id)?
                .version
                .context("missing package version")?;
            last = last.max(version.build_number()?);
        }
        Ok(last + 1)
    }

    /// Publish the outputs of one build and return their package IDs.
    pub(super) fn publish(&self, proto: &Root, manifests: Vec<Manifest>) -> Result<Vec<String>> {
        let key: &Path = &self.key();
        repo::publish_packages(PublishRequest {
            repo: &self.repo(),
            keys: key,
            input: PackageInput::Expanded { proto, manifests },
        })
    }
}
