//! The scratch publisher and image that the cross-module tests build on.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

use anyhow::Result;
use aws_lc_rs::{
    rand::SystemRandom,
    signature::{Ed25519KeyPair, KeyPair},
};
use jiff::Timestamp;

use crate::{create_image, publish};

pub(crate) const CONFIG: &str = "etc/canopa/compositor.conf";
pub(crate) const COMPOSITOR: &str = "usr/bin/canopa-compositor";
pub(crate) const PLUGIN: &str = "usr/lib/canopa/plugin.so";
pub(crate) const LIBRARY: &str = "usr/lib/libdisplay.so";
pub(crate) const MANPAGE: &str = "usr/share/man/man1/canopa-compositor.1";

/// A scratch publisher repository with one signing key, a proto tree to
/// package files from, and a path for an image.
pub(crate) struct Fixture {
    pub(crate) dir: tempfile::TempDir,
    pub(crate) repo: PathBuf,
    pub(crate) root: PathBuf,
    pub(crate) proto: PathBuf,
    pub(crate) recipe: PathBuf,
    pub(crate) private: PathBuf,
    pub(crate) public: PathBuf,
    /// A client's copy of the repository's version 1 trust root, created for
    /// "canopa" and recreated for another publisher before its first
    /// publication.
    pub(crate) trust: PathBuf,
}

impl Fixture {
    pub(crate) fn new() -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let path = dir.path();
        let proto = path.join("proto");
        fs::create_dir(&proto)?;
        let private = path.join("private.der");
        let public = path.join("public.der");
        let random = SystemRandom::new();
        let key = Ed25519KeyPair::generate_pkcs8(&random).expect("generate key");
        fs::write(&private, key.as_ref())?;
        let key = Ed25519KeyPair::from_pkcs8(key.as_ref()).expect("read generated key");
        let mut spki = hex::decode("302a300506032b6570032100")?;
        spki.extend_from_slice(key.public_key().as_ref());
        fs::write(&public, spki)?;
        let repo = path.join("repo");
        let trust = path.join("trust.json");
        fs::copy(crate::init_trust(&repo, "canopa", &private, None)?, &trust)?;
        Ok(Self {
            trust,
            repo,
            root: path.join("image"),
            recipe: path.join("manifest.kdl"),
            proto,
            private,
            public,
            dir,
        })
    }

    /// Make the repository's trust root name `publisher` while it has no catalog.
    pub(crate) fn trust_publisher(&self, publisher: &str) -> Result<()> {
        if self.repo.join("current").exists()
            || crate::show_trust(&self.trust)?.contains(&format!("Publisher: {publisher}\n"))
        {
            return Ok(());
        }
        fs::remove_dir_all(self.repo.join("trust"))?;
        fs::copy(
            crate::init_trust(&self.repo, publisher, &self.private, None)?,
            &self.trust,
        )?;
        Ok(())
    }

    pub(crate) fn package(&self, name: &str, version: &str, actions: String) -> Result<()> {
        self.package_as("canopa", name, version, actions)
    }

    pub(crate) fn package_as(
        &self,
        publisher: &str,
        name: &str,
        version: &str,
        actions: String,
    ) -> Result<()> {
        let manifest = format!(
            "schema-version 1 kind=\"package-manifest\"\npackage {name:?} publisher={publisher:?} version={version:?} {{\n{actions}}}\n"
        );
        fs::write(&self.recipe, manifest)?;
        self.trust_publisher(publisher)?;
        publish(&self.repo, &self.proto, &self.recipe, &self.private)?;
        Ok(())
    }

    pub(crate) fn file(&self, path: &str, bytes: &str, mode: &str, extra: &str) -> Result<String> {
        let output = self.proto.join(path);
        fs::create_dir_all(output.parent().unwrap())?;
        fs::write(output, bytes)?;
        Ok(format!("    file {path:?} mode={mode:?} {extra}\n"))
    }

    pub(crate) fn create(&self) -> Result<()> {
        create_image(
            &self.root,
            &self.repo,
            "canopa",
            &self.trust,
            "x86_64",
            BTreeMap::from([("doc.man".to_owned(), false)]),
        )?;
        Ok(())
    }

    /// Export the "canopa" release and sign it as the TUF repository
    /// `mirror` at metadata `version`, with `root` and its key `tuf_key`.
    pub(crate) fn sign_release(
        &self,
        mirror: &Path,
        version: u64,
        expires: Timestamp,
        root: &Path,
        tuf_key: &Path,
    ) -> Result<()> {
        self.sign_publisher_release(mirror, version, expires, root, tuf_key, "canopa")
    }

    /// [`Fixture::sign_release`] for `publisher`'s release.
    pub(crate) fn sign_publisher_release(
        &self,
        mirror: &Path,
        version: u64,
        expires: Timestamp,
        root: &Path,
        tuf_key: &Path,
        publisher: &str,
    ) -> Result<()> {
        fs::create_dir(mirror)?;
        let export = mirror.join("export");
        crate::release::export(&self.repo, publisher, &self.trust, &export)?;
        crate::test_tuf::sign_export(
            &export,
            mirror,
            version,
            expires,
            root,
            tuf_key,
            tough::editor::signed::PathExists::Fail,
        )
    }
}

/// A dependency action on exactly `version` of `name`.
pub(crate) fn dependency(kind: &str, name: &str, version: &str) -> String {
    format!("    {kind} {name:?} version=\"={version}\"\n")
}

/// Copy the directory tree `from` to `to`.
pub(crate) fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}
