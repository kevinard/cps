//! `cps kernel livepatch candidates`: which installed livepatches apply to the
//! running kernel build, what the kernel has loaded, and which set to activate.
//!
//! The report reads package metadata, module files and sysfs only. It never
//! loads a module, so a scheduler can run it after every boot to decide
//! whether activation must be repeated.

use std::{
    collections::BTreeSet,
    fmt::Write as _,
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use object::Object;
use serde::Serialize;

use super::{
    Patch, SYSFS, kernel_build_id, module_name, note_build_id, package_module, read_flag,
    registered_patches, running_release, signature_enforced, verified_module,
};
use crate::{image::Image, model::Dependency};

/// The JSON document of `cps kernel livepatch candidates --json`.
#[derive(Debug, Serialize)]
pub(super) struct Report {
    release: String,
    build_id: String,
    /// Whether the kernel exposes Linux Livepatch.
    supported: bool,
    /// Whether the kernel refuses unsigned modules, which activation requires.
    signature_enforced: bool,
    /// Every registered livepatch, as `cps kernel livepatch status` shows it.
    patches: Vec<Patch>,
    /// Installed packages with a module for this kernel build, by package name.
    candidates: Vec<Candidate>,
    status: Status,
    /// Package names to activate, in order. Empty unless `status` is
    /// `pending` or `active`.
    order: Vec<String>,
    /// Why `status` is `ambiguous` or `blocked`.
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

/// Whether the installed candidates form one set that CPS can activate.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Status {
    /// No installed package has a module for the running kernel build.
    None,
    /// The set is known and at least one of its modules is not active.
    Pending,
    /// Every module in the set is active and matches its installed bytes.
    Active,
    /// Package metadata does not establish one compatible set.
    Ambiguous,
    /// A candidate failed verification, or the kernel cannot activate it.
    Blocked,
}

/// One installed package's module for the running kernel build.
#[derive(Debug, Serialize)]
pub(super) struct Candidate {
    /// Installed package name.
    package: String,
    /// Exact package ID, `cps://PUBLISHER/NAME@VERSION`.
    id: String,
    /// Module name, which is also its livepatch name in sysfs.
    module: Option<String>,
    path: Option<String>,
    sha256: Option<String>,
    /// GNU build ID of the installed module file.
    module_build_id: Option<String>,
    state: State,
    /// GNU build ID of the loaded module with this name, if one is loaded.
    loaded_build_id: Option<String>,
    /// Whether the loaded module is the installed one. `None` when none is loaded.
    identity: Option<Identity>,
    /// Other candidates this one must be activated after (its `require` dependencies).
    after: Vec<String>,
    /// Packages this one declares it supersedes or conflicts with (its `exclude` dependencies).
    excludes: Vec<String>,
    /// Why verification failed. A failed candidate blocks the whole set.
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// What the kernel holds for a candidate's module name.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum State {
    /// Installed but not loaded, as after a reboot into the same kernel.
    Installed,
    /// Loaded, but not an enabled livepatch: disabled, or replaced by a
    /// cumulative patch. Linux cannot enable it again until it is unloaded.
    Loaded,
    Enabling,
    Active,
    Disabling,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Identity {
    /// The loaded module has the installed module's GNU build ID.
    Match,
    /// A different module with the same name is loaded.
    Mismatch,
    /// One of the two modules has no GNU build ID to compare.
    Unknown,
}

pub(super) fn run(json: bool) -> Result<()> {
    let image = Image::open_query(Path::new("/"))?;
    let report = report(&image, Path::new(SYSFS), &running_release()?)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    print!("{}", report.text());
    Ok(())
}

/// Build the report for the kernel whose sysfs is at `sys`.
pub(super) fn report(image: &Image, sys: &Path, release: &str) -> Result<Report> {
    let build_id =
        kernel_build_id(sys)?.context("the running kernel has no exposed GNU build ID")?;
    image.require_clean()?;
    let patches = registered_patches(sys)?;
    let supported = patches.is_some();
    let mut candidates = Vec::new();
    for (package, installed) in image.installed()? {
        let manifest = &installed.published.manifest;
        let mut candidate = Candidate {
            id: manifest.id(),
            module: None,
            path: None,
            sha256: None,
            module_build_id: None,
            state: State::Installed,
            loaded_build_id: None,
            identity: None,
            after: Vec::new(),
            excludes: Vec::new(),
            error: None,
            package,
        };
        // Identify the module before verifying it, so a failure names it.
        if let Ok((path, name, sha256)) = package_module(&manifest.action, &build_id) {
            candidate.path = Some(path.to_owned());
            candidate.module = Some(name.to_owned());
            candidate.sha256 = Some(sha256.to_owned());
        }
        let checked = (|| {
            let Some((mut file, name)) =
                verified_module(image, &candidate.package, &installed, &build_id)?
            else {
                return Ok(None);
            };
            anyhow::ensure!(
                module_name(&mut file, release)? == name,
                "module name differs from its packaged path"
            );
            let mut bytes = Vec::new();
            io::Seek::rewind(&mut file)?;
            file.read_to_end(&mut bytes)?;
            candidate.module_build_id = object::File::parse(&*bytes)?.build_id()?.map(hex::encode);
            Ok(Some(()))
        })();
        match checked {
            Ok(None) => continue,
            Ok(Some(())) => {}
            Err(error) => candidate.error = Some(format!("{error:#}")),
        }
        for dependency in &manifest.dependency {
            match dependency {
                Dependency::Require(target) => candidate.after.push(target.package.clone()),
                Dependency::Exclude(target) => candidate.excludes.push(target.package.clone()),
                _ => {}
            }
        }
        candidates.push(candidate);
    }
    // Ordering only relates candidates to each other.
    let names: BTreeSet<_> = candidates.iter().map(|c| c.package.clone()).collect();
    for candidate in &mut candidates {
        candidate.after.retain(|name| names.contains(name));
        observe(sys, candidate)?;
    }
    let signature_enforced = signature_enforced(sys)?;
    let (status, order, reason) = select(&candidates, supported, signature_enforced);
    Ok(Report {
        release: release.to_owned(),
        build_id,
        supported,
        signature_enforced,
        patches: patches.unwrap_or_default(),
        candidates,
        status,
        order,
        reason,
    })
}

/// Read what the kernel holds for the candidate's module without loading anything.
fn observe(sys: &Path, candidate: &mut Candidate) -> Result<()> {
    let Some(module) = &candidate.module else {
        return Ok(());
    };
    let patch = sys.join("kernel/livepatch").join(module);
    let loaded = sys.join("module").join(module);
    let registered = (
        read_flag(&patch.join("enabled"))?,
        read_flag(&patch.join("transition"))?,
    );
    candidate.state = match registered {
        (Some(true), Some(false)) => State::Active,
        (Some(true), Some(true)) => State::Enabling,
        (Some(false), Some(true)) => State::Disabling,
        _ if loaded.try_exists()? => State::Loaded,
        _ => State::Installed,
    };
    if candidate.state == State::Installed {
        return Ok(());
    }
    candidate.loaded_build_id = loaded_build_id(&loaded)?;
    candidate.identity = Some(
        match (&candidate.module_build_id, &candidate.loaded_build_id) {
            (Some(installed), Some(loaded)) if installed == loaded => Identity::Match,
            (Some(_), Some(_)) => Identity::Mismatch,
            _ => Identity::Unknown,
        },
    );
    Ok(())
}

/// The GNU build ID that Linux exports for a loaded module.
fn loaded_build_id(module: &Path) -> Result<Option<String>> {
    let path: PathBuf = module.join("notes/.note.gnu.build-id");
    match fs::read(&path) {
        Ok(bytes) => note_build_id(&bytes),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

/// Decide whether `candidates` form one compatible set and in which order to
/// activate it.
///
/// Metadata establishes a set only when its `require` dependencies order every
/// candidate after the previous one. Two candidates with no declared order are
/// ambiguous: they may patch the same functions, and a cumulative patch
/// replaces every earlier one when it is enabled. A newer cumulative patch
/// supersedes an older package by excluding it, so the two are never installed
/// together; installed candidates that exclude each other are ambiguous.
fn select(
    candidates: &[Candidate],
    supported: bool,
    signature_enforced: bool,
) -> (Status, Vec<String>, Option<String>) {
    let blocked = |reason: String| (Status::Blocked, Vec::new(), Some(reason));
    let ambiguous = |reason: String| (Status::Ambiguous, Vec::new(), Some(reason));
    if candidates.is_empty() {
        return (Status::None, Vec::new(), None);
    }
    if let Some(candidate) = candidates.iter().find(|c| c.error.is_some()) {
        let error = candidate.error.as_deref().unwrap_or_default();
        return blocked(format!("{}: {error}", candidate.package));
    }
    for candidate in candidates {
        if let Some(excluded) = candidate
            .excludes
            .iter()
            .find(|name| candidates.iter().any(|other| &other.package == *name))
        {
            return ambiguous(format!(
                "{} excludes installed livepatch {excluded}",
                candidate.package
            ));
        }
    }
    // Each step must leave exactly one candidate whose predecessors are all
    // placed, so the order is total.
    let mut order: Vec<&Candidate> = Vec::new();
    while order.len() < candidates.len() {
        let mut ready = candidates.iter().filter(|candidate| {
            !order
                .iter()
                .any(|placed| placed.package == candidate.package)
                && candidate
                    .after
                    .iter()
                    .all(|name| order.iter().any(|placed| &placed.package == name))
        });
        match (ready.next(), ready.next()) {
            (Some(next), None) => order.push(next),
            (Some(a), Some(b)) => {
                return ambiguous(format!(
                    "{} and {} declare no order between them",
                    a.package, b.package
                ));
            }
            (None, _) => {
                return ambiguous("the remaining livepatches require each other".to_owned());
            }
        }
    }
    let names = order.iter().map(|c| c.package.clone()).collect();
    for candidate in &order {
        let module = candidate.module.as_deref().unwrap_or_default();
        match candidate.identity {
            Some(Identity::Mismatch) => {
                return blocked(format!(
                    "a different module named {module} is loaded; it must be unloaded before \
                     {} can be activated",
                    candidate.package
                ));
            }
            Some(Identity::Unknown) => {
                return blocked(format!(
                    "cannot confirm that the loaded {module} is the module installed by {}",
                    candidate.package
                ));
            }
            Some(Identity::Match) | None => {}
        }
    }
    if order.iter().all(|c| c.state == State::Active) {
        return (Status::Active, names, None);
    }
    if let Some(candidate) = order
        .iter()
        .find(|c| matches!(c.state, State::Loaded | State::Disabling))
    {
        return blocked(format!(
            "{} is loaded but not enabled; unload it before activating it again",
            candidate.module.as_deref().unwrap_or_default()
        ));
    }
    if !supported {
        return blocked("the running kernel does not expose Linux Livepatch".to_owned());
    }
    if !signature_enforced {
        return blocked(
            "enable kernel module signature enforcement before applying a livepatch".to_owned(),
        );
    }
    (Status::Pending, names, None)
}

impl Report {
    fn text(&self) -> String {
        let mut out = format!("Linux {} build ID {}\n", self.release, self.build_id);
        let status = match self.status {
            Status::None => "no livepatch for this kernel build".to_owned(),
            Status::Pending => format!("pending: activate {}", self.order.join(", then ")),
            Status::Active => format!("active: {}", self.order.join(", ")),
            Status::Ambiguous | Status::Blocked => format!(
                "{}: {}",
                if self.status == Status::Ambiguous {
                    "ambiguous"
                } else {
                    "blocked"
                },
                self.reason.as_deref().unwrap_or_default()
            ),
        };
        let _ = writeln!(out, "Status {status}");
        for candidate in &self.candidates {
            let state = match candidate.state {
                State::Installed => "installed",
                State::Loaded => "loaded",
                State::Enabling => "enabling",
                State::Active => "active",
                State::Disabling => "disabling",
            };
            let _ = write!(
                out,
                "{} {} {state}",
                candidate.id,
                candidate.module.as_deref().unwrap_or("-")
            );
            if candidate.identity == Some(Identity::Mismatch) {
                out.push_str(" (different module loaded)");
            }
            if let Some(error) = &candidate.error {
                let _ = write!(out, " (failed verification: {error})");
            }
            out.push('\n');
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Request, test_support::Fixture};

    const RELEASE: &str = "6.12.0-test";
    const KERNEL: [u8; 4] = [0xaa, 0xbb, 0xcc, 0xdd];
    const OTHER_KERNEL: [u8; 4] = [0x11, 0x22, 0x33, 0x44];

    /// One ELF note record as Linux exports it in sysfs.
    fn note(build_id: &[u8]) -> Vec<u8> {
        let mut note = Vec::new();
        note.extend_from_slice(&4u32.to_ne_bytes());
        note.extend_from_slice(&u32::try_from(build_id.len()).unwrap().to_ne_bytes());
        note.extend_from_slice(&object::elf::NT_GNU_BUILD_ID.to_ne_bytes());
        note.extend_from_slice(b"GNU\0");
        note.extend_from_slice(build_id);
        note.resize(note.len().next_multiple_of(4), 0);
        note
    }

    /// A relocatable ELF livepatch module with `.modinfo` and a GNU build ID.
    fn module(name: &str, build_id: &[u8]) -> Vec<u8> {
        let modinfo = format!("livepatch=Y\0vermagic={RELEASE} SMP mod_unload\0name={name}\0");
        let notes = note(build_id);
        let names = b"\0.modinfo\0.note.gnu.build-id\0.shstrtab\0";
        // Section data follows the ELF header; section headers come last.
        let mut data = vec![0; 64];
        let mut sections = vec![[0u64; 8]];
        for (name, kind, align, bytes) in [
            (1, 1, 1, modinfo.as_bytes()),
            (10, 7, 4, &notes[..]),
            (29, 3, 1, &names[..]),
        ] {
            data.resize(data.len().next_multiple_of(8), 0);
            sections.push([
                name | (kind << 32),
                0,
                0,
                data.len() as u64,
                bytes.len() as u64,
                0,
                align,
                0,
            ]);
            data.extend_from_slice(bytes);
        }
        data.resize(data.len().next_multiple_of(8), 0);
        let section_offset = data.len() as u64;
        for [
            name_kind,
            flags,
            addr,
            offset,
            size,
            link_info,
            align,
            entsize,
        ] in sections
        {
            for value in [name_kind as u32, (name_kind >> 32) as u32] {
                data.extend_from_slice(&value.to_ne_bytes());
            }
            for value in [flags, addr, offset, size] {
                data.extend_from_slice(&value.to_ne_bytes());
            }
            data.extend_from_slice(&link_info.to_ne_bytes());
            for value in [align, entsize] {
                data.extend_from_slice(&value.to_ne_bytes());
            }
        }
        let little = u8::from(cfg!(target_endian = "little"));
        let mut header = vec![0x7f, b'E', b'L', b'F', 2, 2 - little, 1];
        header.resize(16, 0);
        header.extend_from_slice(&1u16.to_ne_bytes()); // ET_REL
        header.extend_from_slice(&62u16.to_ne_bytes()); // EM_X86_64
        header.extend_from_slice(&1u32.to_ne_bytes());
        header.extend_from_slice(&[0; 16]); // entry, program headers
        header.extend_from_slice(&section_offset.to_ne_bytes());
        header.extend_from_slice(&0u32.to_ne_bytes());
        for value in [64u16, 0, 0, 64, 4, 3] {
            header.extend_from_slice(&value.to_ne_bytes());
        }
        data[..64].copy_from_slice(&header);
        data
    }

    /// A scratch sysfs for a kernel with `build_id`, signature enforcement
    /// and Linux Livepatch.
    fn sysfs(dir: &Path, build_id: &[u8]) -> Result<PathBuf> {
        let sys = dir.join("sys");
        fs::create_dir_all(sys.join("kernel/livepatch"))?;
        fs::create_dir_all(sys.join("module/module/parameters"))?;
        fs::write(sys.join("kernel/notes"), note(build_id))?;
        fs::write(sys.join("module/module/parameters/sig_enforce"), "Y\n")?;
        Ok(sys)
    }

    /// Load module `name` with `build_id` into the scratch kernel, registered
    /// as an enabled livepatch when `enabled` is set.
    fn load(sys: &Path, name: &str, build_id: &[u8], enabled: Option<bool>) -> Result<()> {
        let notes = sys.join("module").join(name).join("notes");
        fs::create_dir_all(&notes)?;
        fs::write(notes.join(".note.gnu.build-id"), note(build_id))?;
        if let Some(enabled) = enabled {
            let patch = sys.join("kernel/livepatch").join(name);
            fs::create_dir_all(&patch)?;
            fs::write(patch.join("enabled"), format!("{}\n", u8::from(enabled)))?;
            fs::write(patch.join("transition"), "0\n")?;
        }
        Ok(())
    }

    /// Publish livepatch package `package` with module `module` for the
    /// scratch kernel, plus extra manifest lines.
    fn publish(f: &Fixture, package: &str, name: &str, build_id: &[u8], extra: &str) -> Result<()> {
        let path = format!(
            "{}/{}/{name}.ko",
            super::super::PACKAGE_DIR,
            hex::encode(KERNEL)
        );
        let file = f.proto.join(&path);
        fs::create_dir_all(file.parent().unwrap())?;
        fs::write(file, module(name, build_id))?;
        f.package(
            package,
            "1.0.0-0",
            format!("    file {path:?} mode=\"0644\"\n{extra}"),
        )
    }

    fn install(f: &Fixture, packages: &[&str]) -> Result<()> {
        let plan = crate::plan(
            &f.root,
            Request::Install {
                packages: packages.iter().map(|&name| name.to_owned()).collect(),
            },
        )?;
        crate::apply(&f.root, &plan)?;
        Ok(())
    }

    fn check(f: &Fixture, sys: &Path) -> Result<Report> {
        report(&Image::open_query(&f.root)?, sys, RELEASE)
    }

    fn states(report: &Report) -> Vec<(&str, State)> {
        report
            .candidates
            .iter()
            .map(|c| (c.package.as_str(), c.state))
            .collect()
    }

    #[test]
    fn reboot_into_the_same_kernel_needs_activation_again() -> Result<()> {
        let f = Fixture::new()?;
        publish(&f, "livepatch/a", "lp_a", b"module-a", "")?;
        f.create()?;
        install(&f, &["livepatch/a"])?;
        let sys = sysfs(f.dir.path(), &KERNEL)?;

        let report = check(&f, &sys)?;
        assert_eq!(report.status, Status::Pending);
        assert_eq!(report.order, ["livepatch/a"]);
        let candidate = &report.candidates[0];
        assert_eq!(candidate.id, "cps://canopa/livepatch/a@1.0.0-0");
        assert_eq!(candidate.module.as_deref(), Some("lp_a"));
        assert_eq!(candidate.state, State::Installed);
        assert_eq!(candidate.identity, None);
        assert_eq!(
            candidate.module_build_id.as_deref(),
            Some(hex::encode(b"module-a").as_str())
        );

        // The kernel reports the installed module as active.
        load(&sys, "lp_a", b"module-a", Some(true))?;
        let report = check(&f, &sys)?;
        assert_eq!(report.status, Status::Active);
        assert_eq!(states(&report), [("livepatch/a", State::Active)]);
        assert_eq!(report.candidates[0].identity, Some(Identity::Match));
        Ok(())
    }

    #[test]
    fn a_new_kernel_without_a_patch_has_no_candidates() -> Result<()> {
        let f = Fixture::new()?;
        publish(&f, "livepatch/a", "lp_a", b"module-a", "")?;
        f.create()?;
        install(&f, &["livepatch/a"])?;
        let sys = sysfs(f.dir.path(), &OTHER_KERNEL)?;

        let report = check(&f, &sys)?;
        assert_eq!(report.status, Status::None);
        assert!(report.candidates.is_empty() && report.order.is_empty());
        assert_eq!(report.build_id, hex::encode(OTHER_KERNEL));
        Ok(())
    }

    #[test]
    fn a_superseding_patch_replaces_the_active_one() -> Result<()> {
        let f = Fixture::new()?;
        publish(&f, "livepatch/a", "lp_a", b"module-a", "")?;
        publish(
            &f,
            "livepatch/b",
            "lp_b",
            b"module-b",
            "    exclude \"livepatch/a\"\n",
        )?;
        f.create()?;
        install(&f, &["livepatch/b"])?;
        let sys = sysfs(f.dir.path(), &KERNEL)?;
        // The older patch from the replaced package is still active.
        load(&sys, "lp_a", b"module-a", Some(true))?;

        let report = check(&f, &sys)?;
        assert_eq!(report.status, Status::Pending);
        assert_eq!(report.order, ["livepatch/b"]);
        assert_eq!(report.candidates[0].excludes, ["livepatch/a"]);
        assert_eq!(report.patches.len(), 1);
        assert_eq!(report.patches[0].name, "lp_a");

        // The cumulative patch replaced lp_a, which stays loaded until unloaded.
        fs::remove_dir_all(sys.join("kernel/livepatch/lp_a"))?;
        load(&sys, "lp_b", b"module-b", Some(true))?;
        let report = check(&f, &sys)?;
        assert_eq!(report.status, Status::Active);
        assert_eq!(report.order, ["livepatch/b"]);
        Ok(())
    }

    #[test]
    fn unrelated_matches_are_ambiguous_until_ordered() -> Result<()> {
        let f = Fixture::new()?;
        publish(&f, "livepatch/a", "lp_a", b"module-a", "")?;
        publish(&f, "livepatch/b", "lp_b", b"module-b", "")?;
        publish(
            &f,
            "livepatch/c",
            "lp_c",
            b"module-c",
            "    require \"livepatch/a\"\n",
        )?;
        f.create()?;
        install(&f, &["livepatch/a", "livepatch/b"])?;
        let sys = sysfs(f.dir.path(), &KERNEL)?;

        let report = check(&f, &sys)?;
        assert_eq!(report.status, Status::Ambiguous);
        assert!(report.order.is_empty());
        assert_eq!(
            report.reason.as_deref(),
            Some("livepatch/a and livepatch/b declare no order between them")
        );

        // A declared dependency orders the stack.
        let f = Fixture::new()?;
        publish(&f, "livepatch/a", "lp_a", b"module-a", "")?;
        publish(
            &f,
            "livepatch/c",
            "lp_c",
            b"module-c",
            "    require \"livepatch/a\"\n",
        )?;
        f.create()?;
        install(&f, &["livepatch/c"])?;
        let sys = sysfs(f.dir.path(), &KERNEL)?;
        let report = check(&f, &sys)?;
        assert_eq!(report.status, Status::Pending);
        assert_eq!(report.order, ["livepatch/a", "livepatch/c"]);
        Ok(())
    }

    #[test]
    fn a_changed_module_or_a_different_loaded_module_blocks_activation() -> Result<()> {
        let f = Fixture::new()?;
        publish(&f, "livepatch/a", "lp_a", b"module-a", "")?;
        f.create()?;
        install(&f, &["livepatch/a"])?;
        let sys = sysfs(f.dir.path(), &KERNEL)?;

        // A module with the same name but other bytes is loaded.
        load(&sys, "lp_a", b"rebuilt", Some(true))?;
        let report = check(&f, &sys)?;
        assert_eq!(report.status, Status::Blocked);
        assert_eq!(report.candidates[0].identity, Some(Identity::Mismatch));

        // The installed file no longer matches its signed manifest digest.
        fs::remove_dir_all(sys.join("module/lp_a"))?;
        fs::remove_dir_all(sys.join("kernel/livepatch/lp_a"))?;
        let path = f.root.join(report.candidates[0].path.as_ref().unwrap());
        fs::write(&path, module("lp_a", b"tampered"))?;
        let report = check(&f, &sys)?;
        assert_eq!(report.status, Status::Blocked);
        let error = report.candidates[0].error.as_deref().unwrap();
        assert!(error.contains("SHA-256 mismatch"), "{error}");
        assert_eq!(report.candidates[0].module.as_deref(), Some("lp_a"));

        // Activation also needs module signature enforcement.
        fs::write(&path, module("lp_a", b"module-a"))?;
        fs::write(sys.join("module/module/parameters/sig_enforce"), "N\n")?;
        let report = check(&f, &sys)?;
        assert_eq!(report.status, Status::Blocked);
        assert!(!report.signature_enforced);
        Ok(())
    }

    /// The scalar paths of a JSON document, as `tests/json-output.sh` lists them.
    fn keys(value: &serde_json::Value) -> String {
        fn walk(value: &serde_json::Value, path: &str, out: &mut BTreeSet<String>) {
            let join = |key: &str| {
                if path.is_empty() {
                    key.to_owned()
                } else {
                    format!("{path}.{key}")
                }
            };
            match value {
                serde_json::Value::Object(object) => {
                    for (key, child) in object {
                        walk(child, &join(key), out);
                    }
                }
                serde_json::Value::Array(items) => {
                    for item in items {
                        walk(item, &join("[]"), out);
                    }
                }
                _ => {
                    out.insert(path.to_owned());
                }
            }
        }
        let mut paths = BTreeSet::new();
        walk(value, "", &mut paths);
        paths.into_iter().map(|path| path + "\n").collect()
    }

    /// `docs/reference/json.md` documents this shape. The document reads the
    /// running kernel, so this test pins it instead of `tests/json-output.sh`.
    #[test]
    fn json_shape_is_pinned() -> Result<()> {
        let f = Fixture::new()?;
        publish(&f, "livepatch/a", "lp_a", b"module-a", "")?;
        f.create()?;
        install(&f, &["livepatch/a"])?;
        let sys = sysfs(f.dir.path(), &KERNEL)?;
        load(&sys, "lp_a", b"module-a", Some(true))?;
        let actual = keys(&serde_json::to_value(check(&f, &sys)?)?);
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/golden/json/livepatch-candidates.keys");
        if std::env::var_os("CPS_UPDATE_GOLDEN").is_some() {
            fs::write(&path, &actual)?;
        }
        let expected = fs::read_to_string(&path)
            .with_context(|| format!("reading {}; set CPS_UPDATE_GOLDEN=1", path.display()))?;
        assert_eq!(
            expected, actual,
            "the JSON shape changed; see docs/reference/json.md"
        );
        Ok(())
    }
}
