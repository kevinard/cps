//! Everyday package operations on a running, registered Btrfs system.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use rustix::{
    fs::{FlockOperation, Mode, OFlags, flock},
    io::Errno,
};
use serde::{Deserialize, Serialize};

use crate::{
    BootEnvironment, GitSnapshotRef, PackageChange, PhasedUpdateDeferred, Plan, PlanOptions,
    ReleaseAdvisory, Request, TransactionPhase, TransactionProgress,
    apply::{
        PayloadCacheStatus, PublisherFetchError, abort_live, apply_live, payload_cache_status,
        repair_pending_live, resume_live,
    },
    boot::{
        TrialPolicy, backup_directory, backup_running_btrfs, cancel_prepared_trial,
        discard_auto_staged_btrfs_trial, discard_btrfs_trial, entry_id, etc_merge, is_read_only,
        is_registered_btrfs, make_writable, pending_trial, prune_btrfs_boot_environments,
        rollback_btrfs_boot_environment, stage_running_btrfs, validate_environment_name,
        with_running_environment,
    },
    fetch_plan,
    git_install::{GitBuild, GitBuildConfig, GitSource, GitStore},
    image::publishers::{EndedTrack, PublisherTarget, ended_tracks, register_git_publisher},
    image::root::Root,
    image::{Image, Settings},
    kdl_format::{BtrfsConfig, ImageDefinition, UnattendedUpgradeConfig, read_image_definition},
    list_boot_environments,
    model::validate_publisher,
    plan::{
        ReleaseTarget, SystemMode, UpdateDiagnostics, UpdateSelection, inspect_update_with_state,
        matching_advisories, plan_system,
    },
    query::{InstallSource, SelectSource, select_install_sources},
    release::{
        Mirror, MirrorSources, PublisherFreshness, SyncRequest, SyncTarget, image_config_dir,
        prune_system_payloads, refresh_url_publishers, sync_profile_for_image, sync_release,
        url_publisher_freshness,
    },
    systemd::LiveServices,
    transaction_progress,
};

pub(crate) use crate::boot::{BootPruneReport, BootRemoval, EtcMergeReport, TrialDiscard};
pub(crate) use crate::git_install::{GitChange, GitSignatures, GitSignedObject};
pub(crate) use crate::plan::HeldBackUpdate;

pub(crate) const CONFIG: &str = "/etc/cps/image.kdl";
/// Starts `cps-finalize-trial.service`, whose stop merges /etc into the
/// pending trial at shutdown. It lives in /run, so it lasts for one boot.
pub(crate) const FINALIZE_FLAG: &str = "/run/cps/finalize-trial";
/// Records that an auto-staged trial was discarded for a live change so
/// `cps-restage.service` can re-stage from cached catalogs after a debounce
/// window. It lives in /run, so it lasts for one boot.
pub(crate) const RESTAGE_FLAG: &str = "/run/cps/restage-pending";
const HANDOVER_REQUEST: &str = "/run/cps/staged-handover";
/// World-readable summary of an upgrade whose payloads were pre-fetched into
/// `/var/lib/cps`, read unprivileged by `cps status`.
pub(crate) const PREFETCHED_UPGRADE: &str = "/var/lib/cps/prefetched-upgrade.json";
const PREFETCHED_UPGRADE_FORMAT: u32 = 1;
const MAX_PREFETCHED_UPGRADE_BYTES: u64 = 64 * 1024;
const ROOT: &str = "/";
const GIT_TOOLCHAIN: &str = "/usr/share/cps/git-build/toolchain.kdl";
/// The pins `toolchain "default"` stands for with the packaged configuration.
const GIT_DEFAULT_TOOLCHAIN: &str = "/usr/share/cps/git-build/toolchain.default.kdl";

pub(crate) struct System {
    config: PathBuf,
    definition: ImageDefinition,
    plan_options: PlanOptions,
    base_only: bool,
    live_only: bool,
    excluded_packages: BTreeSet<String>,
    deferred_publishers: BTreeSet<String>,
}

/// A Git commit built and ready to install.
pub(crate) struct GitInstall {
    /// The package ID of the build.
    pub(crate) package: String,
    /// The publisher this install registered. Remove it again if the install
    /// does not go ahead.
    pub(crate) added_publisher: Option<String>,
}

/// The running system as the target of a publisher edit. The environments
/// lock keeps transactions and boot changes out while the edit runs.
pub(crate) struct RunningImage<'a> {
    system: &'a System,
    _held: &'a EnvironmentsLock,
}

impl PublisherTarget for RunningImage<'_> {
    fn root(&self) -> &Path {
        Path::new(ROOT)
    }

    fn edit(&self, edit: &mut dyn FnMut(&mut Image, bool) -> Result<()>) -> Result<()> {
        let discarded = self
            .system
            .discard_pending_auto_staged(self._held, "to update publishers")?;
        let boot = self.system.boot();
        with_running_environment(
            &boot.volume,
            &boot.esp,
            boot.activation.root_partuuid.as_deref(),
            TrialPolicy::Strict,
            |root, id, revision| {
                let mut image = Image::open_for_live_apply(root, id, revision)?;
                image.require_clean()?;
                edit(&mut image, true)
            },
        )?;
        clear_prefetched_upgrade();
        note_live_restage(discarded.is_some());
        Ok(())
    }
}

#[derive(Debug)]
pub(crate) struct RetryBaseOnly;

impl std::fmt::Display for RetryBaseOnly {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("an optional publisher could not supply its payloads")
    }
}

impl std::error::Error for RetryBaseOnly {}

/// The result of `cps boot finalize-trial`.
#[derive(Debug)]
pub(crate) enum Finalized {
    /// No trial is selected to replace the running root at the next boot.
    NoTrial,
    /// The trial was staged without a merge base, so its /etc stays as staged.
    NoBase { trial: String },
    Merged {
        trial: String,
        report: EtcMergeReport,
    },
}

pub(crate) struct Change {
    plan: Plan,
    boot_reason: Option<String>,
    live_services: Option<LiveServices>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum UpdateStatus {
    UpToDate,
    UpdatesAvailable,
    Deferred,
    Blocked,
}

#[derive(Debug, Serialize)]
pub(crate) struct UpdateReport {
    pub status: UpdateStatus,
    pub changes: Vec<PackageChange>,
    pub held_back: Vec<HeldBackUpdate>,
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub deferred_publishers: BTreeSet<String>,
    /// Refresh policy and cache age of each URL-added publisher.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub publisher_freshness: Vec<PublisherFreshness>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub advisories: Vec<ReleaseAdvisory>,
    /// Followed tracks their publishers have ended, with their successors.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub end_of_life: Vec<EndedTrack>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phased_update: Option<PhasedUpdateDeferred>,
    /// The signed release the upgrade would apply, on images that follow a
    /// release profile.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release: Option<ReleaseTarget>,
    pub blockers: Vec<String>,
    pub reboot_required: Option<bool>,
    pub reboot_reason: Option<String>,
    /// Pending auto-staged trial that already holds the planned upgrade.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub staged_trial: Option<String>,
    /// Whether all file payloads for planned updates are already verified in
    /// the local publisher caches.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payloads_cached: Option<bool>,
    /// Total bytes of missing payloads remaining to download for planned updates.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub download_bytes: Option<u64>,
}

/// Summary of an upgrade whose payloads were pre-fetched into the local
/// repository cache and are ready to apply with `cps upgrade`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct PrefetchedUpgrade {
    pub base_revision: u64,
    pub packages: usize,
    pub summary: String,
    pub reboot_required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reboot_reason: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PrefetchedUpgradeRecord {
    format: u32,
    image: String,
    base_revision: u64,
    #[serde(default)]
    publisher_generation: u64,
    #[serde(default)]
    catalogs: BTreeMap<String, String>,
    packages: usize,
    summary: String,
    reboot_required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reboot_reason: Option<String>,
}

impl PrefetchedUpgradeRecord {
    fn from_change(change: &Change) -> Self {
        let plan = change.saved_plan();
        let changes = change.packages();
        let packages = changes
            .iter()
            .filter(|package| package.from.is_some() || package.to.is_some())
            .count();
        let reboot_reason = change.boot_reason().map(str::to_owned);
        Self {
            format: PREFETCHED_UPGRADE_FORMAT,
            image: plan.image.clone(),
            base_revision: plan.base_revision,
            publisher_generation: plan.publisher_generation(),
            catalogs: plan.catalogs.clone(),
            packages,
            summary: prefetched_upgrade_summary(changes),
            reboot_required: reboot_reason.is_some(),
            reboot_reason,
        }
    }

    fn into_summary(
        self,
        settings: &Settings,
        catalogs: &BTreeMap<String, String>,
    ) -> Option<PrefetchedUpgrade> {
        if self.format != PREFETCHED_UPGRADE_FORMAT
            || self.image != settings.id
            || self.base_revision != settings.revision
            || self.publisher_generation != settings.publisher_generation
            || self.catalogs != *catalogs
            || self.reboot_required != self.reboot_reason.is_some()
        {
            return None;
        }
        Some(PrefetchedUpgrade {
            base_revision: self.base_revision,
            packages: self.packages,
            summary: self.summary,
            reboot_required: self.reboot_required,
            reboot_reason: self.reboot_reason,
        })
    }
}

impl UpdateReport {
    fn from_plan(
        result: Result<Change>,
        held_back: Vec<HeldBackUpdate>,
        advisories: Vec<ReleaseAdvisory>,
        deferred_publishers: BTreeSet<String>,
        staged_trial: Option<String>,
        payload_cache: Option<PayloadCacheStatus>,
    ) -> Self {
        let phased_update = result
            .as_ref()
            .err()
            .and_then(|error| error.downcast_ref::<PhasedUpdateDeferred>())
            .cloned();
        let (status, changes, blockers, reboot_reason) = match result {
            Ok(change) => {
                if staged_trial.is_some() {
                    (
                        UpdateStatus::UpToDate,
                        Vec::new(),
                        Vec::new(),
                        change.boot_reason,
                    )
                } else {
                    let all_deferred_by_live_only =
                        !held_back.is_empty() && held_back.iter().all(|update| update.live_only);
                    let status = if !change.is_empty() {
                        UpdateStatus::UpdatesAvailable
                    } else if (!deferred_publishers.is_empty() && held_back.is_empty())
                        || all_deferred_by_live_only
                    {
                        UpdateStatus::Deferred
                    } else if held_back.is_empty() {
                        UpdateStatus::UpToDate
                    } else {
                        UpdateStatus::Blocked
                    };
                    (
                        status,
                        change.packages().to_vec(),
                        Vec::new(),
                        change.boot_reason,
                    )
                }
            }
            Err(_) if phased_update.is_some() => {
                (UpdateStatus::Deferred, Vec::new(), Vec::new(), None)
            }
            Err(error) => (
                UpdateStatus::Blocked,
                Vec::new(),
                vec![format!("{error:#}")],
                None,
            ),
        };
        let payload_cache = (status == UpdateStatus::UpdatesAvailable)
            .then_some(payload_cache)
            .flatten();
        Self {
            status,
            changes,
            held_back,
            deferred_publishers,
            publisher_freshness: Vec::new(),
            advisories,
            end_of_life: Vec::new(),
            phased_update,
            release: None,
            blockers,
            reboot_required: (status != UpdateStatus::Blocked)
                .then_some(staged_trial.is_some() || reboot_reason.is_some()),
            reboot_reason,
            staged_trial,
            payloads_cached: payload_cache.map(|cache| cache.payloads_cached),
            download_bytes: payload_cache.map(|cache| cache.download_bytes),
        }
    }
}

impl Change {
    pub(crate) fn from_plan(plan: Plan, stage_packages: &BTreeSet<String>) -> Self {
        let boot_reason = plan.boot_reason(stage_packages);
        let mut change = Self {
            plan,
            boot_reason,
            live_services: None,
        };
        change.record_mode();
        change
    }

    /// Record in the plan how it runs, so the plan that `--save-plan` writes
    /// and the plan that runs have the same bytes and ID.
    fn record_mode(&mut self) {
        self.plan.system = Some(self.mode());
    }

    pub(crate) fn is_empty(&self) -> bool {
        !self.plan.changes_image()
    }

    pub(crate) fn packages(&self) -> &[PackageChange] {
        self.plan.package_changes()
    }

    pub(crate) fn saved_plan(&self) -> &Plan {
        &self.plan
    }

    pub(crate) fn boot_reason(&self) -> Option<&str> {
        self.boot_reason.as_deref()
    }

    pub(crate) fn service_effects(&self) -> Vec<String> {
        let mut effects = self
            .plan
            .systemd
            .iter()
            .map(|action| format!("Run systemd {} for {}", action.kind(), action.name()))
            .chain(
                self.plan
                    .triggers
                    .iter()
                    .map(|trigger| format!("Run trigger {}", trigger.label())),
            )
            .collect::<Vec<_>>();
        if self.boot_reason.is_none()
            && let Some(services) = &self.live_services
        {
            effects.extend(services.preview());
        }
        effects
    }

    pub(crate) fn summary(&self) -> String {
        self.plan.summary()
    }

    /// How this change runs on the system: in place, staged in a trial
    /// boot environment, or as a recovery root.
    pub(crate) fn mode(&self) -> SystemMode {
        match (&self.boot_reason, self.plan.is_recovery()) {
            (None, _) => SystemMode::Live,
            (Some(_), false) => SystemMode::Staged,
            (Some(_), true) => SystemMode::Recovery,
        }
    }

    /// The plan to save, which records how it runs on the system.
    pub(crate) fn to_saved(&self) -> Plan {
        self.plan.clone()
    }

    /// Route a nonempty change through the trial boot workflow.
    pub(crate) fn with_staging(mut self) -> Self {
        if !self.is_empty() {
            self.boot_reason
                .get_or_insert_with(|| "--stage was requested".into());
        }
        self.record_mode();
        self
    }
}

/// Proof that this process holds the boot environments lock. Methods that
/// change boot environments take it, so a caller cannot forget the lock and
/// no method takes it a second time.
pub(crate) struct EnvironmentsLock {
    _file: crate::lock_order::Held,
}

impl System {
    pub(crate) fn load(config: &Path) -> Result<Self> {
        let definition = read_image_definition(config)?;
        ensure!(
            definition.boot_btrfs.is_some(),
            "{} needs a boot-btrfs node for system package commands",
            config.display()
        );
        Ok(Self {
            config: config.to_owned(),
            definition,
            plan_options: PlanOptions::default(),
            base_only: false,
            live_only: false,
            excluded_packages: BTreeSet::new(),
            deferred_publishers: BTreeSet::new(),
        })
    }

    pub(crate) fn unattended_upgrade(&self) -> &UnattendedUpgradeConfig {
        &self.definition.unattended_upgrade
    }

    pub(crate) fn with_install_recommends(mut self, enabled: bool) -> Self {
        self.plan_options.install_recommends = enabled;
        self
    }

    pub(crate) fn with_force_phased_update(mut self, enabled: bool) -> Self {
        self.plan_options.force_phased_update = enabled;
        self
    }

    pub(crate) fn with_base_only(mut self, enabled: bool) -> Self {
        self.base_only = enabled;
        self
    }

    pub(crate) fn set_base_only(&mut self, enabled: bool) {
        self.base_only = enabled;
    }

    pub(crate) fn with_live_only(mut self, enabled: bool) -> Self {
        self.live_only = enabled;
        self
    }

    pub(crate) fn set_live_only(&mut self, enabled: bool) {
        self.live_only = enabled;
    }

    pub(crate) fn with_excluded_packages(mut self, patterns: BTreeSet<String>) -> Self {
        self.excluded_packages = patterns;
        self
    }

    /// Refresh catalogs once for an upgrade and remember any deferred optional
    /// publishers across subsequent cached planning passes.
    pub(crate) fn refresh_for_upgrade(&mut self, refresh: bool) -> Result<BTreeSet<String>> {
        self.check_running_allowing_auto_staged()?;
        let deferred = self.refresh_for_request(&Request::Update, refresh)?;
        self.deferred_publishers.clone_from(&deferred);
        Ok(deferred)
    }

    /// Signed release profile advisories that currently affect installed
    /// packages on the running system, read from cached catalogs.
    pub(crate) fn matching_advisories(&self) -> Result<Vec<ReleaseAdvisory>> {
        self.check_running_allowing_auto_staged()?;
        matching_advisories(Path::new(ROOT))
    }

    /// The configured EFI System Partition and Btrfs top-level volume.
    pub(crate) fn boot_paths(&self) -> (&Path, &Path) {
        let boot = self.boot();
        (&boot.esp, &boot.volume)
    }

    fn boot(&self) -> &BtrfsConfig {
        self.definition
            .boot_btrfs
            .as_ref()
            .expect("validated boot configuration")
    }

    /// Hold this across refresh, confirmation, and application.
    /// Take the boot environments lock, waiting for another CPS command
    /// that holds it.
    pub(crate) fn lock(&self) -> Result<EnvironmentsLock> {
        let held = self.lock_for_finalize()?;
        ensure!(
            !Path::new(HANDOVER_REQUEST).try_exists()?,
            "a staged kernel handover is in progress"
        );
        Ok(held)
    }

    pub(crate) fn lock_for_finalize(&self) -> Result<EnvironmentsLock> {
        let boot = self.boot();
        let volume = fs::canonicalize(&boot.volume)?;
        let environments = fs::canonicalize(&boot.environments)?;
        ensure!(
            environments != volume && environments.starts_with(&volume),
            "the environments directory must be beneath the Btrfs top-level mount"
        );
        let lock = File::open(&environments)?;
        let metadata = lock.metadata()?;
        ensure!(
            metadata.is_dir() && metadata.uid() == 0 && metadata.mode() & 0o022 == 0,
            "the environments directory must be owned by root and writable only by root"
        );
        match flock(&lock, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => {}
            Err(Errno::WOULDBLOCK) => {
                eprintln!("Waiting for another CPS command to release the boot environments");
                flock(&lock, FlockOperation::LockExclusive)?;
            }
            Err(error) => return Err(error.into()),
        }
        Ok(EnvironmentsLock {
            _file: crate::lock_order::Held::new(crate::lock_order::Level::Environments, lock),
        })
    }

    /// Prune a system cache while retaining payloads for its registered boot roots
    /// and the given image locks.
    pub(crate) fn prune_cache(
        &self,
        _held: &EnvironmentsLock,
        request: crate::release::CachePrune<'_>,
    ) -> Result<crate::release::PruneReport> {
        let apply = request.apply;
        let boot = self.boot();
        let report = crate::boot::with_registered_images(
            &boot.volume,
            &boot.esp,
            boot.activation.root_partuuid.as_deref(),
            |images| crate::release::prune_with_registered_roots(request, images),
        )?;
        if apply && !report.blobs.is_empty() {
            clear_prefetched_upgrade();
        }
        Ok(report)
    }

    fn prune_after_transaction(&self, _held: &EnvironmentsLock) {
        let Some(versions) = self.definition.cache_keep_versions else {
            return;
        };
        let boot = self.boot();
        let result = crate::boot::with_registered_images(
            &boot.volume,
            &boot.esp,
            boot.activation.root_partuuid.as_deref(),
            |images| {
                let mut seen = BTreeSet::new();
                for (_, image) in images {
                    let publishers = image.publishers()?;
                    for publisher in publishers.as_slice() {
                        if !seen.insert(publisher.repo.clone()) {
                            continue;
                        }
                        let result = (|| -> Result<()> {
                            if publisher.repo.join(".tuf").try_exists()? {
                                let report = prune_system_payloads(publisher, images, versions)?;
                                if !report.blobs.is_empty() {
                                    eprintln!(
                                        "Pruned {} cached payload(s) for {}, {} bytes",
                                        report.blobs.len(),
                                        publisher.name,
                                        report.bytes,
                                    );
                                }
                            }
                            Ok(())
                        })();
                        if let Err(error) = result {
                            eprintln!(
                                "Warning: could not prune {}'s cache: {error:#}",
                                publisher.name
                            );
                        }
                    }
                }
                Ok(())
            },
        );
        if let Err(error) = result {
            eprintln!("Warning: could not prune system caches: {error:#}");
        }
    }

    pub(crate) fn publisher_cache(&self, publisher: &str) -> Result<PathBuf> {
        validate_publisher(publisher)?;
        self.check_running_allowing_auto_staged()?;
        // This sibling subvolume is shared by the running root and its trials.
        Ok(self
            .boot()
            .environments
            .join("repositories")
            .join(publisher))
    }

    fn git_build(&self) -> Result<GitBuildConfig<'_>> {
        let definition = &self.definition;
        let (toolchain, default_toolchain) = match &definition.git_toolchain_config {
            Some(config) => (
                config.as_path(),
                definition.git_default_toolchain.as_deref(),
            ),
            None => {
                let config = Path::new(GIT_TOOLCHAIN);
                ensure!(
                    config.is_file(),
                    "install system/git-build or set git-toolchain-config in the system image \
                     configuration"
                );
                (config, Some(Path::new(GIT_DEFAULT_TOOLCHAIN)))
            }
        };
        Ok(GitBuildConfig {
            toolchain,
            default_toolchain,
            worker: definition.git_worker_config.as_deref(),
        })
    }

    /// The running system as the target of a publisher edit.
    pub(crate) fn running<'a>(&'a self, held: &'a EnvironmentsLock) -> RunningImage<'a> {
        RunningImage {
            system: self,
            _held: held,
        }
    }

    /// Build an explicitly selected Git commit and register its publisher.
    /// Returns `None` when `approve` declines the build.
    pub(crate) fn prepare_git_install(
        &self,
        held: &EnvironmentsLock,
        url: &str,
        reference: GitSnapshotRef<'_>,
        signatures: Option<GitSignatures>,
        approve: impl FnOnce(&GitChange) -> Result<bool>,
    ) -> Result<Option<GitInstall>> {
        self.check_running_allowing_auto_staged()?;
        let source = GitSource::new(url, reference, signatures)?;
        let build =
            GitBuild::prepare(&source, None)?.context("Git install has no selected commit")?;
        let state = Image::open_query(Path::new(ROOT))?.state()?;
        if let Some(package) = state.installed.get(&build.manifest.name) {
            ensure!(
                package.published.manifest.publisher == build.manifest.publisher,
                "{} is already installed from another source; remove it before changing its source",
                build.manifest.name
            );
        }
        if !approve(&build.change)? {
            return Ok(None);
        }
        let config = self.git_build()?;
        let store = GitStore::open(self.publisher_cache(&source.publisher())?)?;
        let package = build.publish(&source, &store, &config)?;
        let publisher = source.publisher();
        let discarded = self.discard_pending_auto_staged(held, "to register a Git publisher")?;
        let boot = self.boot();
        let added = with_running_environment(
            &boot.volume,
            &boot.esp,
            boot.activation.root_partuuid.as_deref(),
            TrialPolicy::Strict,
            |root, id, revision| {
                let mut image = Image::open_for_live_apply(root, id, revision)?;
                let added = image.publishers()?.get(&publisher).is_none();
                register_git_publisher(
                    &mut image,
                    source,
                    &store.repo(),
                    &store.trust_root(),
                    true,
                )?;
                Ok(added)
            },
        )?;
        note_live_restage(discarded.is_some());
        Ok(Some(GitInstall {
            package,
            added_publisher: added.then_some(publisher),
        }))
    }

    /// Check opted-in Git sources and build the exact commits approved for this upgrade.
    pub(crate) fn prepare_git_updates(
        &self,
        mut approve: impl FnMut(&GitChange) -> Result<bool>,
    ) -> Result<Vec<String>> {
        self.check_running_allowing_auto_staged()?;
        let state = Image::open_query(Path::new(ROOT))?.state()?;
        let mut updates = Vec::new();
        for (name, package) in &state.installed {
            let manifest = &package.published.manifest;
            let publisher = state
                .publishers
                .get(&manifest.publisher)
                .context("missing installed publisher")?;
            let Some(source) = publisher
                .git
                .as_ref()
                .filter(|source| source.branch().is_some())
            else {
                continue;
            };
            if state.settings.freezes.contains_key(name) {
                continue;
            }
            let build = match GitBuild::prepare(source, Some(manifest)) {
                Ok(Some(build)) => build,
                Ok(None) => continue,
                Err(error) => {
                    eprintln!("Could not check Git update for {name}: {error:#}");
                    continue;
                }
            };
            if approve(&build.change)? {
                let path = self.publisher_cache(&publisher.name)?;
                ensure!(path.is_dir(), "missing Git publisher cache for {name}");
                let store = GitStore::open(path)?;
                ensure!(
                    fs::canonicalize(store.repo())? == publisher.repo
                        && crate::repo::trust_root_genesis(&crate::repo::read_trust_root(
                            &store.trust_root()
                        )?)? == crate::repo::trust_root_genesis(&publisher.key)?,
                    "Git publisher cache or signing key changed for {name}"
                );
                updates.push(build.publish(source, &store, &self.git_build()?)?);
            }
        }
        Ok(updates)
    }

    pub(crate) fn plan(&self, request: Request, refresh: bool) -> Result<Change> {
        self.plan_request(request, refresh, None, &[])
    }

    pub(crate) fn plan_git_upgrade(&self, updates: &[String], refresh: bool) -> Result<Change> {
        self.plan_request(Request::Update, refresh, None, updates)
    }

    pub(crate) fn plan_with_source_selection(
        &self,
        request: Request,
        refresh: bool,
        mut choose: impl FnMut(&str, &[InstallSource]) -> Result<usize>,
    ) -> Result<Change> {
        self.plan_request(request, refresh, Some(&mut choose), &[])
    }

    /// Check the running system with the same refresh and planner as an upgrade.
    pub(crate) fn check_updates(
        config: &Path,
        refresh: bool,
        explain: Option<&str>,
        base_only: bool,
        live_only: bool,
    ) -> UpdateReport {
        let mut held_back = Vec::new();
        let mut advisories = Vec::new();
        let mut deferred = BTreeSet::new();
        let mut freshness = Vec::new();
        let mut end_of_life = Vec::new();
        let mut staged_trial = None;
        let mut payload_cache = None;
        let mut release = None;
        let result = (|| {
            let system = Self::load(config)?
                .with_base_only(base_only)
                .with_live_only(live_only);
            let _lock = system.lock()?;
            system.check_running_allowing_auto_staged()?;
            let refreshed = system.refresh_for_request(&Request::Update, refresh);
            // Report freshness even when a refresh fails under the policy.
            freshness = system.publisher_freshness().unwrap_or_default();
            deferred = refreshed?;
            end_of_life = ended_tracks(Path::new(ROOT))?;
            release = crate::plan::release_target(Path::new(ROOT))?;
            let diagnostics = UpdateDiagnostics {
                held_back: &mut held_back,
                explain,
                advisories: Some(&mut advisories),
            };
            let (plan, next) = inspect_update_with_state(
                Path::new(ROOT),
                diagnostics,
                UpdateSelection {
                    git_updates: &[],
                    deferred_publishers: Some(&deferred),
                    live_only,
                    stage_packages: live_only.then_some(&system.definition.stage_packages),
                    exclude_packages: None,
                },
            )?;
            let change = Change::from_plan(plan, &system.definition.stage_packages);
            if !change.is_empty() && change.boot_reason().is_some() {
                staged_trial = system.matching_auto_staged_trial(change.saved_plan())?;
            }
            if !change.is_empty() && staged_trial.is_none() {
                payload_cache = Some(payload_cache_status(change.saved_plan(), &next)?);
            }
            Ok(change)
        })();
        let mut report = UpdateReport::from_plan(
            result,
            held_back,
            advisories,
            deferred,
            staged_trial,
            payload_cache,
        );
        report.publisher_freshness = freshness;
        report.end_of_life = end_of_life;
        report.release = release;
        report
    }

    /// The followed tracks their publishers have ended, read offline.
    pub(crate) fn ended_tracks(&self) -> Result<Vec<EndedTrack>> {
        ended_tracks(Path::new(ROOT))
    }

    /// Refresh policy and cache age of each URL-added publisher, without network access.
    pub(crate) fn publisher_freshness(&self) -> Result<Vec<PublisherFreshness>> {
        url_publisher_freshness(Path::new(ROOT), &self.definition.refresh_policies)
    }

    fn plan_request(
        &self,
        mut request: Request,
        refresh: bool,
        choose: Option<&mut SelectSource<'_>>,
        git_updates: &[String],
    ) -> Result<Change> {
        ensure!(
            request.applies_live(),
            "{} provisions a new image; run it with --root on an empty image",
            request.operation()
        );
        self.check_running_allowing_auto_staged()?;
        let mut deferred = self.refresh_for_request(&request, refresh)?;
        let updating = matches!(request, Request::Update | Request::UpdateProfile);
        if updating {
            deferred.extend(self.deferred_publishers.iter().cloned());
        }
        if let (
            Request::Install { packages } | Request::InstallBuildDeps { packages },
            Some(choose),
        ) = (&mut request, choose)
        {
            select_install_sources(Path::new(ROOT), packages, choose)?;
        }
        let apply_exclusions = (updating || matches!(request, Request::Autoremove))
            && !self.excluded_packages.is_empty();
        let (plan, services) = plan_system(
            Path::new(ROOT),
            request,
            self.plan_options,
            UpdateSelection {
                git_updates,
                deferred_publishers: Some(&deferred),
                live_only: self.live_only,
                stage_packages: self.live_only.then_some(&self.definition.stage_packages),
                exclude_packages: apply_exclusions.then_some(&self.excluded_packages),
            },
        )?;
        let mut change = Change::from_plan(plan, &self.definition.stage_packages);
        change.live_services = Some(services);
        Ok(change)
    }

    /// The change a plan saved on this system describes, to run the way it
    /// was saved.
    pub(crate) fn saved_change(&self, plan: Plan) -> Result<Change> {
        let mode = plan
            .system
            .context("the plan was saved for an image; apply it with --root naming that image")?;
        self.check_running_allowing_auto_staged()?;
        let required = plan.boot_reason(&self.definition.stage_packages);
        let boot_reason = match mode {
            SystemMode::Live => {
                if let Some(reason) = required {
                    bail!(
                        "the plan was saved as a live change, but it now requires a reboot because \
                         {reason}; plan the change again"
                    );
                }
                None
            }
            SystemMode::Staged => {
                Some(required.unwrap_or_else(|| "the plan was saved staged".to_owned()))
            }
            SystemMode::Recovery => {
                ensure!(
                    plan.is_recovery(),
                    "the saved recovery plan is not a repair or revert"
                );
                Some(required.unwrap_or_else(|| "the plan was saved as a recovery".to_owned()))
            }
        };
        Ok(Change {
            plan,
            boot_reason,
            live_services: None,
        })
    }

    /// Download and verify the payloads a plan saved on this system needs.
    pub(crate) fn fetch_saved(&self, plan: &Plan, archives: &[(String, PathBuf)]) -> Result<usize> {
        ensure!(
            plan.system.is_some(),
            "the plan was saved for an image; fetch it with --root naming that image"
        );
        self.check_running_allowing_auto_staged()?;
        crate::fetch_plan_with_archives(Path::new(ROOT), plan, archives)
    }

    /// Download and verify payloads for a planned system change without
    /// applying or staging it.
    pub(crate) fn fetch(&self, _held: &EnvironmentsLock, change: &Change) -> Result<usize> {
        self.check_running_allowing_auto_staged()?;
        self.fetch_change_payloads(change)
    }

    fn fetch_change_payloads(&self, change: &Change) -> Result<usize> {
        match fetch_plan(Path::new(ROOT), &change.plan) {
            Ok(count) => Ok(count),
            Err(error) => {
                if !self.base_only
                    && matches!(
                        change.plan.request,
                        Request::Update | Request::UpdateProfile
                    )
                    && let Some(PublisherFetchError(name)) =
                        error.downcast_ref::<PublisherFetchError>()
                    && self.is_optional_publisher(name).unwrap_or(false)
                {
                    return Err(error.context(RetryBaseOnly));
                }
                Err(error.context("fetching the approved packages"))
            }
        }
    }

    /// Return a human-readable reason if a non-replaceable trial or different
    /// boot environment is waiting for reboot, so unattended runs can skip cleanly.
    pub(crate) fn pending_boot_switch(&self) -> Result<Option<String>> {
        let (running, entries) = self.boot_status()?;
        if entries
            .iter()
            .any(|entry| entry.id == running && entry.tries_left.is_some())
        {
            return Ok(Some(format!(
                "the running root ({running}) is an unblessed trial"
            )));
        }
        if let Some(next) = entries
            .iter()
            .find(|entry| entry.is_default && entry.id != running)
        {
            if next.tries_left.is_some() {
                if next.auto_staged {
                    return Ok(None);
                }
                return Ok(Some(format!(
                    "a trial is pending ({}); reboot or run `cps boot discard-trial`",
                    next.id
                )));
            }
            return Ok(Some(format!(
                "a different boot environment ({}) is selected for the next boot",
                next.id
            )));
        }
        Ok(None)
    }

    /// The ID of a pending auto-staged trial whose fallback is the running root, if any.
    pub(crate) fn pending_auto_staged_trial(&self) -> Result<Option<String>> {
        let boot = self.boot();
        Ok(pending_trial(
            &boot.volume,
            &boot.esp,
            boot.activation.root_partuuid.as_deref(),
        )?
        .filter(|trial| trial.auto_staged)
        .map(|trial| trial.id))
    }

    /// The ID of the pending auto-staged trial if its committed image already
    /// holds the exact `plan`.
    pub(crate) fn matching_auto_staged_trial(&self, plan: &Plan) -> Result<Option<String>> {
        let boot = self.boot();
        let Some(trial) = pending_trial(
            &boot.volume,
            &boot.esp,
            boot.activation.root_partuuid.as_deref(),
        )?
        .filter(|trial| trial.auto_staged) else {
            return Ok(None);
        };
        let image = Image::open_query_root(trial.root)?;
        Ok(trial_matches_plan(&image, plan)?.then_some(trial.id))
    }

    /// Cancel and remove any pending auto-staged trial whose fallback is `/`,
    /// printing a notice with `reason`. Returns the discarded trial ID.
    pub(crate) fn discard_pending_auto_staged(
        &self,
        held: &EnvironmentsLock,
        reason: &str,
    ) -> Result<Option<String>> {
        let boot = self.boot();
        let Some(discard) = discard_auto_staged_btrfs_trial(&boot.esp, &boot.volume)? else {
            return Ok(None);
        };
        clear_finalize_flag();
        self.remove_empty_staging_directories(held);
        for (id, error) in &discard.prune.failed {
            eprintln!("Warning: could not remove discarded auto-staged trial {id}: {error}");
        }
        if let Some(id) = &discard.cancelled {
            eprintln!("Discarded auto-staged trial {id} {reason}.");
        }
        Ok(discard.cancelled)
    }

    pub(crate) fn apply(&self, held: &EnvironmentsLock, change: &Change) -> Result<Option<String>> {
        self.apply_with_options(held, change, ApplyOptions::default())
    }

    pub(crate) fn apply_with_options(
        &self,
        held: &EnvironmentsLock,
        change: &Change,
        options: ApplyOptions,
    ) -> Result<Option<String>> {
        self.check_running_allowing_auto_staged()?;
        self.fetch_change_payloads(change)?;
        let boot = self.boot();
        if change.boot_reason.is_none() {
            let discarded = self.discard_pending_auto_staged(held, "to apply live changes")?;
            if let Err(error) = etc_merge::remove_leftovers(&Root::open(Path::new(ROOT))?) {
                eprintln!("Warning: could not remove /etc merge leftovers: {error:#}");
            }
            // A repair or revert restores package files on a root that fails
            // verification, so its snapshot could not boot as known-good.
            if boot.live_backup && change.plan.has_changes() && !change.plan.is_recovery() {
                // Refuse a live change that cannot run before saving a backup for it.
                with_running_environment(
                    &boot.volume,
                    &boot.esp,
                    boot.activation.root_partuuid.as_deref(),
                    TrialPolicy::Strict,
                    |_, _, _| Ok(()),
                )?;
                let id = self.backup_running(held).context(
                    "creating the backup boot environment before the live change. Remove old \
                     environments with `cps boot prune`, or set live-backup=#false in \
                     boot-btrfs to change the running root without a backup",
                )?;
                eprintln!("Saved the running system as boot environment {id}");
            }
            with_running_environment(
                &boot.volume,
                &boot.esp,
                boot.activation.root_partuuid.as_deref(),
                TrialPolicy::Strict,
                |root, id, revision| {
                    apply_live(
                        Image::open_for_live_apply(root, id, revision)?,
                        &change.plan,
                        &self.definition.stage_packages,
                    )
                },
            )?;
            clear_prefetched_upgrade();
            if options.restage_on_discard {
                note_live_restage(discarded.is_some());
            }
            self.prune_after_transaction(held);
            return Ok(None);
        }

        let _ = self.discard_pending_auto_staged(held, "before staging the new trial")?;
        self.prune_before_staging(held, &self.staging_directory(change)?.join("root"));
        let root = self.stage_change(held, change)?;
        self.select_staged(held, &root, options.auto_staged)
            .map(Some)
    }

    /// Register a staged trial at `root` and select it for the next boot.
    fn select_staged(
        &self,
        held: &EnvironmentsLock,
        root: &Path,
        auto_staged: bool,
    ) -> Result<String> {
        let boot = self.boot();
        // The trial is selected below, but its /etc is merged at shutdown.
        etc_merge::require_merge(&Image::open_query(root)?)?;
        let mut activation = boot.activation.clone();
        activation.auto_staged = auto_staged;
        let id = if boot.uefi {
            activation.activate_btrfs_uefi(root, &boot.volume, &boot.esp)
        } else if boot.uki {
            activation.activate_btrfs_uki(root, &boot.volume, &boot.esp)
        } else {
            activation.activate_btrfs(root, &boot.volume, &boot.esp)
        }
        .with_context(|| format!("activating the prepared environment at {}", root.display()))?;
        arm_finalize();
        disarm_restage();
        clear_prefetched_upgrade();
        self.prune_after_transaction(held);
        Ok(id)
    }

    /// Stage a saved staged plan as a trial without selecting it, so the next
    /// boot still starts the running system. Returns the trial's boot entry ID.
    ///
    /// A retry reuses the staged root. `select_prepared` selects the trial
    /// later, and `cancel_prepared` removes it.
    pub(crate) fn prepare(&self, held: &EnvironmentsLock, change: &Change) -> Result<String> {
        ensure!(
            change.boot_reason.is_some() && !change.plan.is_recovery(),
            "only a staged plan prepares a trial; this plan changes the running system"
        );
        self.check_running_allowing_auto_staged()?;
        let running = Image::open_query(Path::new(ROOT))?.settings()?;
        ensure!(
            change.plan.image == running.id && change.plan.base_revision == running.revision,
            "the plan was saved for {} revision {}, and {} revision {} is running; plan the \
             change again",
            change.plan.image,
            change.plan.base_revision,
            running.id,
            running.revision
        );
        self.fetch_change_payloads(change)?;
        let staged = self.staging_directory(change)?.join("root");
        if staged.try_exists()? {
            ensure!(
                !is_registered_btrfs(&Root::open(&staged)?)?,
                "a selection of this plan's trial already started; finish it with `cps apply \
                 PLAN`, or cancel it with `cps boot discard-trial --prepared {}`",
                change.plan.id()?
            );
        }
        // Pruning frees space for the snapshot and never changes the selection.
        self.prune_before_staging(held, &staged);
        let root = self.stage_change(held, change)?;
        let image = Image::open_query(&root)?;
        etc_merge::require_merge(&image)?;
        let settings = image.settings()?;
        Ok(entry_id(&settings.id, settings.boot_revision()))
    }

    /// The staged root that `prepare` left for plan `plan_id`, checked
    /// against the running system it must still descend from.
    fn prepared_root(&self, plan_id: &str) -> Result<PathBuf> {
        crate::model::validate_digest(plan_id).context("invalid plan ID")?;
        let root = self
            .boot()
            .environments
            .join(format!("upgrade-{plan_id}/root"));
        ensure!(
            root.try_exists()?,
            "no trial is prepared for plan {plan_id}"
        );
        self.check_running_allowing_auto_staged()?;
        let staged = Image::open_query(&root)?;
        let settings = staged.settings()?;
        let running = Image::open_query(Path::new(ROOT))?.settings()?;
        let parent = settings
            .boot_parent
            .as_ref()
            .context("the prepared root records no base")?;
        ensure!(
            parent.id == running.id && parent.image_revision() == running.revision,
            "the running system changed after trial {plan_id} was prepared: it was staged from \
             {} revision {}, and {} revision {} is running. Prepare the plan again",
            parent.id,
            parent.image_revision(),
            running.id,
            running.revision
        );
        drop(staged);
        check_staged(&root, plan_id, &running.id, running.revision)?;
        Ok(root)
    }

    /// Compare the running system with the trial prepared for `plan_id`
    /// without changing anything. Fails like `select_prepared` when the
    /// running system changed since the trial was staged, or when the
    /// staged root fails verification.
    pub(crate) fn preview_prepared(
        &self,
        _held: &EnvironmentsLock,
        plan_id: &str,
        paths: bool,
    ) -> Result<(String, crate::ImageDiff)> {
        let root = self.prepared_root(plan_id)?;
        let staged = Image::open_query(&root)?;
        etc_merge::require_merge(&staged)?;
        let settings = staged.settings()?;
        let diff = crate::image::diff::diff_open_images(
            &Image::open_query(Path::new(ROOT))?,
            &staged,
            paths,
        )?;
        Ok((entry_id(&settings.id, settings.boot_revision()), diff))
    }

    /// Select the trial prepared for `plan_id` for the next boot, refusing
    /// it if the running image or its revision changed since it was staged.
    pub(crate) fn select_prepared(&self, held: &EnvironmentsLock, plan_id: &str) -> Result<String> {
        let root = self.prepared_root(plan_id)?;
        let _ = self.discard_pending_auto_staged(held, "before selecting the prepared trial")?;
        self.prune_before_staging(held, &root);
        self.select_staged(held, &root, false)
    }

    /// Remove the trial prepared for `plan_id` without changing the boot
    /// selection or any other environment. Returns its boot entry ID, or
    /// `None` when nothing was prepared. A retry after an interruption
    /// finishes the removal.
    pub(crate) fn cancel_prepared(
        &self,
        held: &EnvironmentsLock,
        plan_id: &str,
    ) -> Result<Option<String>> {
        crate::model::validate_digest(plan_id).context("invalid plan ID")?;
        let boot = self.boot();
        let output = boot.environments.join(format!("upgrade-{plan_id}"));
        let cancelled = cancel_prepared_trial(&boot.esp, &boot.volume, &output)?;
        // Also clears a capture that an interrupted `prepare` left.
        self.remove_empty_staging_directories(held);
        Ok(cancelled)
    }

    /// Snapshot the running root as a known-good environment.
    ///
    /// A retry after an interrupted backup or an aborted live change reuses
    /// the backup of the same revision.
    fn backup_running(&self, held: &EnvironmentsLock) -> Result<String> {
        let boot = self.boot();
        let settings = Image::open_query(Path::new(ROOT))?.settings()?;
        let output = boot
            .environments
            .join(backup_directory(&settings.id, settings.revision));
        let root = output.join("root");
        if root.try_exists()? {
            let backup = Image::open_query(&root)?.settings()?;
            let id = entry_id(&backup.id, backup.boot_revision());
            if list_boot_environments(&boot.esp)?
                .iter()
                .any(|entry| entry.id == id && !entry.is_retiring)
            {
                // An interrupted backup may have stopped before this step.
                make_writable(&Root::open(&root)?)?;
                return Ok(id);
            }
        } else {
            if output.try_exists()? {
                fs::remove_dir(&output).with_context(|| {
                    format!("removing the empty backup directory {}", output.display())
                })?;
            }
            // Make room on the ESP for the backup's boot files.
            self.prune_quietly(
                held,
                boot.auto_prune.then_some(boot.keep_environments),
                None,
            );
            backup_running_btrfs(&output, &boot.exclude_subvolumes)?;
        }
        let id = boot
            .activation
            .register_btrfs_backup(&root, &boot.volume, &boot.esp, boot.uki, boot.uefi, None)
            .with_context(|| format!("registering the backup at {}", root.display()))?;
        // The snapshot stays read-only until it is verified and registered.
        // The boot menu can start it, so it must then be writable like any
        // other root.
        make_writable(&Root::open(&root)?)
            .with_context(|| format!("making the backup at {} writable", root.display()))?;
        if boot.auto_prune {
            self.prune_quietly(held, Some(boot.keep_environments), None);
        }
        Ok(id)
    }

    /// Create a named, known-good snapshot without selecting it for boot.
    ///
    /// Like a backup, the snapshot directory is keyed by the running image
    /// and revision, so a retry after an interruption reuses a snapshot only
    /// when it holds the same revision. A snapshot stays read-only until it
    /// is registered.
    pub(crate) fn create_boot_environment(
        &self,
        held: &EnvironmentsLock,
        name: &str,
    ) -> Result<String> {
        validate_environment_name(name)?;
        self.check_running()?;
        let boot = self.boot();
        let settings = Image::open_query(Path::new(ROOT))?.settings()?;
        let entries = list_boot_environments(&boot.esp)?;
        for slot in 0_u64.. {
            let output = boot.environments.join(format!(
                "named-{name}-{}-{}.{slot}",
                settings.id, settings.revision
            ));
            let root = output.join("root");
            if root.try_exists()? {
                let snapshot = Image::open_query(&root)?.settings()?;
                let id = entry_id(&snapshot.id, snapshot.boot_revision());
                match entries.iter().find(|entry| entry.id == id) {
                    None => {}
                    // An interrupted create may have stopped before this step.
                    Some(entry)
                        if entry.name.as_deref() == Some(name)
                            && !entry.is_retiring
                            && is_read_only(&Root::open(&root)?)? =>
                    {
                        make_writable(&Root::open(&root)?)?;
                        return Ok(id);
                    }
                    Some(_) => continue,
                }
            } else {
                // Fail before taking a snapshot. Registration checks again
                // under the ESP lock.
                ensure!(
                    !entries
                        .iter()
                        .any(|entry| entry.name.as_deref() == Some(name)),
                    "boot environment name {name} is already in use"
                );
                if output.try_exists()? {
                    fs::remove_dir(&output).with_context(|| {
                        format!("removing the empty snapshot directory {}", output.display())
                    })?;
                }
                // Make room on the ESP for the environment's boot files.
                self.prune_quietly(
                    held,
                    boot.auto_prune.then_some(boot.keep_environments),
                    None,
                );
                backup_running_btrfs(&output, &boot.exclude_subvolumes)?;
            }
            let id = boot
                .activation
                .register_btrfs_backup(
                    &root,
                    &boot.volume,
                    &boot.esp,
                    boot.uki,
                    boot.uefi,
                    Some(name),
                )
                .with_context(|| {
                    format!("registering the named environment at {}", root.display())
                })?;
            make_writable(&Root::open(&root)?).with_context(|| {
                format!(
                    "making the named environment at {} writable",
                    root.display()
                )
            })?;
            return Ok(id);
        }
        unreachable!()
    }

    /// Request an orderly system reboot into the pending staged trial,
    /// synchronously arming the shutdown `/etc` finalizer first so there is no
    /// race with `cps-finalize-trial.path`.
    pub(crate) fn reboot(&self, _held: &EnvironmentsLock) -> Result<()> {
        ensure!(
            rustix::process::geteuid().is_root(),
            "automatic reboot requires root"
        );
        fs::create_dir_all("/run/cps")?;
        fs::write(FINALIZE_FLAG, b"")?;
        crate::systemd::arm_finalize_service()?;
        crate::systemd::request_reboot()?;
        println!("Requested system reboot.");
        Ok(())
    }

    /// Request an orderly shutdown into the pending staged environment.
    pub(crate) fn handover(&self, _held: &EnvironmentsLock) -> Result<()> {
        ensure!(
            rustix::process::geteuid().is_root(),
            "staged kernel handover requires root"
        );
        let boot = self.boot();
        ensure!(
            boot.activation.pcr_key.is_none(),
            "a staged kernel handover is not measured: PCR 11 keeps the running boot's values, \
             so TPM-bound storage would not unlock. Reboot into the trial instead"
        );
        crate::kernel::handover::check_staged_support()?;
        fs::create_dir_all("/run/cps")?;
        fs::write(FINALIZE_FLAG, b"")?;
        crate::systemd::arm_staged_handover()?;
        let mut request = tempfile::NamedTempFile::new_in("/run/cps")?;
        let id = crate::boot::prepare_handover(&boot.esp, &boot.volume)?;
        let requested = (|| {
            writeln!(request, "{id}")?;
            request
                .persist_noclobber(HANDOVER_REQUEST)
                .context("recording the staged handover after disarming its firmware trial")?;
            if let Err(error) = crate::systemd::request_staged_handover() {
                fs::remove_file(HANDOVER_REQUEST)
                    .context("clearing the staged handover request")?;
                return Err(error);
            }
            anyhow::Ok(())
        })();
        if let Err(error) = requested {
            // Preparing disarmed the trial's firmware selection. Select it
            // again, so a retry or an ordinary reboot still finds it.
            return Err(match crate::boot::restore_handover(&boot.esp, &id) {
                Ok(()) => error.context(format!(
                    "the handover request failed; trial {id} stays selected for the next boot"
                )),
                Err(restore) => error.context(format!(
                    "the handover request failed, and selecting trial {id} again also failed \
                     ({restore:#}). The next boot starts the fallback; stage the change again"
                )),
            });
        }
        println!("Requested kernel handover to {id}");
        Ok(())
    }

    /// Merge the running /etc into the trial selected for the next boot.
    ///
    /// A failed merge leaves the trial's /etc as staged and cancels the
    /// trial, so the next boot keeps every local change.
    pub(crate) fn finalize_trial(&self, _held: &EnvironmentsLock) -> Result<Finalized> {
        if let Err(error) = etc_merge::remove_leftovers(&Root::open(Path::new(ROOT))?) {
            eprintln!("Warning: could not remove /etc merge leftovers: {error:#}");
        }
        match fs::read_to_string(HANDOVER_REQUEST) {
            Ok(id) => return self.finalize_handover(id.trim()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("reading the staged handover request"),
        }
        let boot = self.boot();
        let Some(trial) = pending_trial(
            &boot.volume,
            &boot.esp,
            boot.activation.root_partuuid.as_deref(),
        )?
        else {
            return Ok(Finalized::NoTrial);
        };
        let (id, parent) = (trial.id, trial.parent);
        let merged = (|| {
            let image = Image::open_exclusive_root(trial.root)?;
            etc_merge::finalize(&image, &Root::open(Path::new(ROOT))?)
        })();
        match merged {
            Ok(Some(report)) => Ok(Finalized::Merged { trial: id, report }),
            Ok(None) => Ok(Finalized::NoBase { trial: id }),
            Err(error) => {
                let cancelled =
                    rollback_btrfs_boot_environment(&boot.esp, &boot.volume, Some(&parent));
                Err(match cancelled {
                    Ok(_) => error.context(format!(
                        "merging /etc into trial {id} failed. CPS cancelled the trial, so the \
                         next boot starts {parent} with every local change. Correct the \
                         cause, then stage the change again"
                    )),
                    Err(cancel) => error.context(format!(
                        "merging /etc into trial {id} failed, and cancelling the trial also \
                         failed ({cancel:#}). The next boot starts the trial without the local \
                         changes made since staging; cancel it with `cps boot \
                         discard-trial` to keep them"
                    )),
                })
            }
        }
    }

    fn finalize_handover(&self, id: &str) -> Result<Finalized> {
        let boot = self.boot();
        let report = crate::boot::finalize_handover(&boot.esp, &boot.volume, id, |root| {
            let image = Image::open_exclusive_root(root)?;
            etc_merge::finalize(&image, &Root::open(Path::new(ROOT))?)
        })
        .context(
            "finalizing the staged kernel handover; the next firmware boot starts the fallback",
        )?;
        Ok(match report {
            Some(report) => Finalized::Merged {
                trial: id.to_owned(),
                report,
            },
            None => Finalized::NoBase {
                trial: id.to_owned(),
            },
        })
    }

    /// Start the shutdown merge for a trial pending from an earlier boot.
    pub(crate) fn arm_finalize(&self) -> Result<Option<String>> {
        let boot = self.boot();
        let trial = pending_trial(
            &boot.volume,
            &boot.esp,
            boot.activation.root_partuuid.as_deref(),
        )?;
        Ok(trial.map(|trial| {
            arm_finalize();
            trial.id
        }))
    }

    /// Stage a recovery plan and verify the result before returning its root.
    pub(crate) fn prepare_recovery(
        &self,
        held: &EnvironmentsLock,
        change: &Change,
    ) -> Result<PathBuf> {
        ensure!(
            change.plan.is_recovery(),
            "expected a repair or revert plan"
        );
        self.check_running_allowing_auto_staged()?;
        fetch_plan(Path::new(ROOT), &change.plan)
            .context("fetching the approved repair payloads")?;
        let _ = self.discard_pending_auto_staged(held, "before preparing a recovery root")?;
        self.prune_before_staging(held, &self.staging_directory(change)?.join("root"));
        let root = self.stage_change(held, change)?;
        clear_prefetched_upgrade();
        Ok(root)
    }

    /// The staging directory for `change`, which a retry reuses.
    fn staging_directory(&self, change: &Change) -> Result<PathBuf> {
        let plan_id = change.plan.id()?;
        Ok(self.boot().environments.join(format!("upgrade-{plan_id}")))
    }

    fn stage_change(&self, _held: &EnvironmentsLock, change: &Change) -> Result<PathBuf> {
        let boot = self.boot();
        let plan_id = change.plan.id()?;
        let output = self.staging_directory(change)?;
        let root = output.join("root");
        if root.try_exists()? {
            check_staged(
                &root,
                &plan_id,
                &change.plan.image,
                change.plan.base_revision,
            )?;
        } else {
            if output.try_exists()? {
                ensure!(
                    list_boot_environments(&boot.esp)?
                        .iter()
                        .all(|entry| !entry.is_retiring),
                    "finish retiring boot environments before reusing the staging directory"
                );
                fs::remove_dir(&output).with_context(|| {
                    format!("removing the empty staging directory {}", output.display())
                })?;
            }
            stage_running_btrfs(&output, &change.plan, &boot.exclude_subvolumes)?;
        }
        Ok(root)
    }

    pub(crate) fn resume(&self, held: &EnvironmentsLock) -> Result<Option<u64>> {
        self.resume_transaction(held, false)
    }

    pub(crate) fn resume_with_repair(&self, held: &EnvironmentsLock) -> Result<Option<u64>> {
        self.resume_transaction(held, true)
    }

    fn resume_transaction(&self, held: &EnvironmentsLock, repair: bool) -> Result<Option<u64>> {
        let boot = self.boot();
        let revision = with_running_environment(
            &boot.volume,
            &boot.esp,
            boot.activation.root_partuuid.as_deref(),
            TrialPolicy::Strict,
            |root, id, revision| {
                let image = Image::open_for_live_apply(root, id, revision)?;
                if repair {
                    repair_pending_live(image, &self.definition.stage_packages)
                } else {
                    resume_live(image)
                }
            },
        )?;
        if revision.is_some() {
            clear_prefetched_upgrade();
        }
        self.prune_after_transaction(held);
        Ok(revision)
    }

    /// Abort the interrupted live transaction, returning the running root
    /// to its committed package revision.
    pub(crate) fn abort(&self, held: &EnvironmentsLock, fetch: bool) -> Result<Option<u64>> {
        let boot = self.boot();
        let revision = with_running_environment(
            &boot.volume,
            &boot.esp,
            boot.activation.root_partuuid.as_deref(),
            TrialPolicy::Strict,
            |root, id, revision| abort_live(Image::open_for_live_apply(root, id, revision)?, fetch),
        )?;
        if revision.is_some() {
            clear_prefetched_upgrade();
        }
        self.prune_after_transaction(held);
        Ok(revision)
    }

    pub(crate) fn boot_status(&self) -> Result<(String, Vec<BootEnvironment>)> {
        let settings = Image::open_query(Path::new(ROOT))?.settings()?;
        Ok((
            entry_id(&settings.id, settings.boot_revision()),
            list_boot_environments(&self.boot().esp)?,
        ))
    }

    /// Return the pre-fetched upgrade summary if one is recorded for the
    /// running root's current committed image state and catalog pins. Runs
    /// unprivileged without taking any locks or running the solver.
    pub(crate) fn prefetched_upgrade(&self) -> Option<PrefetchedUpgrade> {
        let image = Image::open_query(Path::new(ROOT)).ok()?;
        let settings = image.settings().ok()?;
        let catalogs = current_catalog_pins(&image, &settings)?;
        read_prefetched_upgrade_at(Path::new(PREFETCHED_UPGRADE), &settings, &catalogs)
    }

    /// Promote a running firmware or handover trial after verifying its health.
    pub(crate) fn bless(&self) -> Result<Option<String>> {
        let boot = self.boot();
        let cmdline = fs::read_to_string("/proc/cmdline")?;
        let blessed = if let Some(id) = crate::boot::handover_trial(&cmdline)? {
            let _held = self.lock()?;
            crate::boot::bless_handover(&boot.esp, &boot.volume, id)?
        } else {
            ensure!(boot.uefi, "configure uefi=#true in boot-btrfs");
            crate::boot::bless_uefi(&boot.esp, &boot.volume)?
        };
        if blessed.is_some() && boot.auto_prune {
            // The promoted trial is the new default, so older roots can retire.
            match self.lock() {
                Ok(held) => self.prune_quietly(&held, Some(boot.keep_environments), None),
                Err(error) => eprintln!("Warning: could not prune boot environments: {error:#}"),
            }
        }
        Ok(blessed)
    }

    /// Apply the retention policy.
    ///
    /// `keep` overrides keep-environments. Failed and abandoned trials are always removed.
    pub(crate) fn prune_boot_environments(
        &self,
        held: &EnvironmentsLock,
        keep: Option<usize>,
        dry_run: bool,
    ) -> Result<BootPruneReport> {
        let boot = self.boot();
        let report = prune_btrfs_boot_environments(
            &boot.esp,
            &boot.volume,
            Some(keep.unwrap_or(boot.keep_environments)),
            dry_run,
            None,
        )?;
        if !dry_run {
            self.remove_empty_staging_directories(held);
        }
        Ok(report)
    }

    /// Cancel a pending or running trial and remove failed trials.
    pub(crate) fn discard_trial(&self, held: &EnvironmentsLock) -> Result<TrialDiscard> {
        let boot = self.boot();
        let discard = discard_btrfs_trial(&boot.esp, &boot.volume)?;
        if !discard.running {
            clear_finalize_flag();
        }
        disarm_restage();
        self.remove_empty_staging_directories(held);
        Ok(discard)
    }

    /// Remove failed trials, and old roots when auto-prune is set, before staging.
    ///
    /// The trial of an interrupted activation of `change` stays, so that
    /// staging and activation resume it.
    fn prune_before_staging(&self, held: &EnvironmentsLock, staged: &Path) {
        let boot = self.boot();
        self.prune_quietly(
            held,
            boot.auto_prune.then_some(boot.keep_environments),
            Some(staged),
        );
    }

    fn prune_quietly(&self, held: &EnvironmentsLock, keep: Option<usize>, staged: Option<&Path>) {
        let boot = self.boot();
        match prune_btrfs_boot_environments(&boot.esp, &boot.volume, keep, false, staged) {
            Ok(report) => {
                for (id, kind) in &report.removed {
                    eprintln!("Removed {} {id}", removal_label(*kind));
                }
                for (id, error) in &report.failed {
                    eprintln!("Warning: could not remove boot environment {id}: {error}");
                }
            }
            Err(error) => eprintln!("Warning: could not prune boot environments: {error:#}"),
        }
        self.remove_empty_staging_directories(held);
    }

    /// Remove `upgrade-*` directories left empty after their roots were destroyed.
    fn remove_empty_staging_directories(&self, _held: &EnvironmentsLock) {
        // Captures that an interrupted staging left behind hold whole roots.
        if let Err(error) = crate::boot::sweep_captures(&self.boot().environments) {
            eprintln!("Warning: could not remove abandoned staging captures: {error:#}");
        }
        let Ok(children) = fs::read_dir(&self.boot().environments) else {
            return;
        };
        for child in children.flatten() {
            let name = child.file_name();
            let name = name.to_string_lossy();
            if (name.starts_with("upgrade-")
                || name.starts_with("backup-")
                || name.starts_with("named-"))
                && child.file_type().is_ok_and(|kind| kind.is_dir())
            {
                // Fails harmlessly while the directory still holds a root.
                let _ = fs::remove_dir(child.path());
            }
        }
    }

    pub(crate) fn transaction_progress(
        &self,
        _held: &EnvironmentsLock,
        plan: &Plan,
        validate: bool,
    ) -> Result<TransactionProgress> {
        let boot = self.boot();
        let (running, entries) = self.boot_status()?;
        let plan_id = plan.id()?;
        let staged = |image: &Image, phase| -> Result<Option<TransactionProgress>> {
            let settings = image.settings()?;
            let revision = settings.boot_revision();
            let from_plan = settings.boot_parent.as_ref().is_some_and(|parent| {
                parent.id == plan.image && parent.image_revision() == plan.base_revision
            }) && plan.base_revision.checked_add(1) == Some(revision);
            if !from_plan || image.applied(&plan_id)? != Some(revision) {
                return Ok(None);
            }
            Ok(Some(TransactionProgress {
                plan_id: plan_id.clone(),
                phase,
                revision,
                boot_environment: Some(entry_id(&settings.id, revision)),
            }))
        };
        let registered = crate::boot::with_registered_images(
            &boot.volume,
            &boot.esp,
            boot.activation.root_partuuid.as_deref(),
            |images| {
                for (id, image) in images {
                    let Some(entry) = entries.iter().find(|entry| entry.id == *id) else {
                        continue;
                    };
                    let phase = if *id == running {
                        if entry.tries_left.is_some() {
                            TransactionPhase::TrialBoot
                        } else {
                            TransactionPhase::BootedKnownGood
                        }
                    } else if entry.is_default {
                        TransactionPhase::StagedForBoot
                    } else {
                        TransactionPhase::InactiveBootEnvironment
                    };
                    if let Some(progress) = staged(image, phase)? {
                        return Ok(Some(progress));
                    }
                }
                Ok(None)
            },
        )?;
        if let Some(progress) = registered {
            return Ok(progress);
        }
        let prepared = boot.environments.join(format!("upgrade-{plan_id}/root"));
        if prepared.try_exists()?
            && let Some(progress) = staged(
                &Image::open_query(&prepared)?,
                TransactionPhase::PreparedForBoot,
            )?
        {
            return Ok(progress);
        }
        transaction_progress(Path::new(ROOT), plan, validate)
    }

    fn check_running(&self) -> Result<()> {
        self.check_running_with(TrialPolicy::Strict)
    }

    fn check_running_allowing_auto_staged(&self) -> Result<()> {
        self.check_running_with(TrialPolicy::AllowAutoStaged)
    }

    fn check_running_with(&self, trial_policy: TrialPolicy) -> Result<()> {
        let boot = self.boot();
        with_running_environment(
            &boot.volume,
            &boot.esp,
            boot.activation.root_partuuid.as_deref(),
            trial_policy,
            |root, id, revision| {
                let image = Image::open_query_root(root)?;
                let settings = image.settings()?;
                ensure!(
                    settings.id == id && settings.boot_revision() == revision,
                    "the running image differs from its boot entry"
                );
                image
                    .require_clean()
                    .context("run cps resume to finish an interrupted live change")
            },
        )
    }

    fn is_optional_publisher(&self, name: &str) -> Result<bool> {
        let publishers = Image::open_query(Path::new(ROOT))?.publishers()?;
        let required = publishers.signed_publishers().len().max(1);
        Ok(publishers.as_slice()[required..]
            .iter()
            .any(|publisher| publisher.name == name)
            && !self
                .definition
                .publishers
                .iter()
                .any(|publisher| publisher.name == name))
    }

    fn refresh_for_request(&self, request: &Request, refresh: bool) -> Result<BTreeSet<String>> {
        let upgrade = matches!(request, Request::Update);
        if refresh && request.refreshes_catalogs() {
            self.refresh_configured_mirrors(upgrade)?;
        }
        if upgrade && (refresh || self.base_only) {
            let required = self
                .definition
                .publishers
                .iter()
                .map(|publisher| publisher.name.as_str())
                .collect();
            return refresh_url_publishers(
                Path::new(ROOT),
                &required,
                self.base_only,
                refresh,
                &self.definition.refresh_policies,
            );
        }
        Ok(BTreeSet::new())
    }

    fn refresh_configured_mirrors(&self, upgrade: bool) -> Result<()> {
        let definition = &self.definition;
        if definition.mirrors.is_empty() {
            return Ok(());
        }
        let image = Image::open_query(Path::new(ROOT))?;
        let publishers = image.publishers()?;
        for publisher in &definition.publishers {
            if definition.mirrors.contains_key(&publisher.name) {
                let installed = publishers.get(&publisher.name).with_context(|| {
                    format!("{} is not configured in the running image", publisher.name)
                })?;
                ensure!(
                    fs::canonicalize(&publisher.repository)? == installed.repo,
                    "the cache path for {} differs from the running image",
                    publisher.name
                );
            }
        }
        drop(image);
        // Reuse a recently synchronized catalog for an install. An explicit
        // upgrade always checks the mirrors for newer releases.
        if !upgrade
            && definition
                .publishers
                .iter()
                .filter(|publisher| definition.mirrors.contains_key(&publisher.name))
                .all(|publisher| fresh(&publisher.repository.join("current")))
        {
            return Ok(());
        }
        eprintln!("Refreshing package catalogs…");
        // The image's local mirror lists, as `cps publisher mirror` reads them.
        let config_dir = &image_config_dir(Path::new(ROOT));
        if definition.release_profile.is_some() {
            sync_profile_for_image(&self.config, true, Path::new(ROOT))?;
        } else {
            for publisher in &definition.publishers {
                if let Some(mirror) = definition.mirrors.get(&publisher.name) {
                    sync_release(SyncRequest {
                        repo: &publisher.repository,
                        trusted_root: &mirror.root,
                        sources: MirrorSources::publisher(
                            Mirror::new(&mirror.metadata, &mirror.targets)?,
                            config_dir,
                            &publisher.name,
                        ),
                        publisher: &publisher.name,
                        trust_key: &publisher.trust_key,
                        index_only: true,
                        target: SyncTarget::Current {
                            image: Some(Path::new(ROOT)),
                            required: &[],
                        },
                    })?;
                }
            }
        }
        Ok(())
    }
}

/// Options controlling how `System::apply_with_options` stages trials and
/// handles discarding a pending auto-staged trial.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ApplyOptions {
    /// Tag a newly staged trial as auto-staged so subsequent live changes or
    /// newer upgrades may replace it.
    pub auto_staged: bool,
    /// Arm or debounce `cps-restage.timer` when a live change discards a
    /// pending auto-staged trial or runs while re-staging is pending.
    pub restage_on_discard: bool,
}

impl Default for ApplyOptions {
    fn default() -> Self {
        Self {
            auto_staged: false,
            restage_on_discard: true,
        }
    }
}

/// Check that the staged root at `root` holds plan `plan_id` applied to
/// `image` at `base_revision`, completely and with intact files.
fn check_staged(root: &Path, plan_id: &str, image: &str, base_revision: u64) -> Result<()> {
    let staged = Image::open_query(root)?;
    staged.require_clean()?;
    let settings = staged.settings()?;
    ensure!(
        settings
            .boot_parent
            .as_ref()
            .is_some_and(|parent| parent.id == image && parent.image_revision() == base_revision)
            && base_revision.checked_add(1) == Some(settings.revision)
            && staged.applied(plan_id)? == Some(settings.revision),
        "existing staged environment does not match the approved transaction"
    );
    for finding in crate::verify::verify_image(&staged)? {
        ensure!(
            !finding.is_error,
            "prepared environment verification failed: {}",
            finding.message
        );
    }
    Ok(())
}

/// Whether `image` is a staged root produced by applying `plan` to its base.
fn trial_matches_plan(image: &Image, plan: &Plan) -> Result<bool> {
    let plan_id = plan.id()?;
    let settings = image.settings()?;
    let revision = settings.boot_revision();
    let from_plan = settings.boot_parent.as_ref().is_some_and(|parent| {
        parent.id == plan.image && parent.image_revision() == plan.base_revision
    }) && plan.base_revision.checked_add(1) == Some(revision);
    Ok(from_plan && image.applied(&plan_id)? == Some(revision))
}

fn clear_finalize_flag() {
    let _ = fs::remove_file(FINALIZE_FLAG);
}

/// Arm or debounce the background re-stage timer after a live change completes.
fn note_live_restage(discarded: bool) {
    if discarded {
        if arm_restage() {
            eprintln!("Scheduled background re-staging via cps-restage.timer.");
        } else {
            eprintln!("The next unattended upgrade will re-stage it.");
        }
    } else {
        debounce_restage();
    }
}

fn arm_restage() -> bool {
    arm_restage_at(
        Path::new(RESTAGE_FLAG),
        crate::systemd::restart_restage_timer,
    )
}

/// Write `flag` and start the re-stage timer with `restart`. A refused start,
/// such as a masked `cps-restage.timer`, removes the flag again so nothing
/// re-stages in the background.
fn arm_restage_at(flag: &Path, restart: impl FnOnce() -> bool) -> bool {
    let written = flag
        .parent()
        .map_or(Ok(()), fs::create_dir_all)
        .and_then(|()| fs::write(flag, b""));
    if written.is_err() {
        return false;
    }
    if restart() {
        true
    } else {
        let _ = fs::remove_file(flag);
        false
    }
}

fn debounce_restage() {
    if Path::new(RESTAGE_FLAG).exists() {
        let _ = crate::systemd::restart_restage_timer();
    }
}

/// Clear any pending background re-stage request and stop its timer.
pub(crate) fn disarm_restage() {
    if fs::remove_file(RESTAGE_FLAG).is_ok() {
        crate::systemd::stop_restage_timer();
    }
}

/// Record a world-readable summary of a pre-fetched upgrade under `/var/lib/cps`
/// so unprivileged `cps status` callers can report that an upgrade is cached
/// and ready to apply.
pub(crate) fn record_prefetched_upgrade(change: &Change) {
    let record = PrefetchedUpgradeRecord::from_change(change);
    if let Err(error) = write_prefetched_upgrade_at(Path::new(PREFETCHED_UPGRADE), &record) {
        eprintln!("Warning: could not record pre-fetched upgrade ({PREFETCHED_UPGRADE}: {error})");
    }
}

/// Clear the recorded pre-fetched upgrade summary, if present.
pub(crate) fn clear_prefetched_upgrade() {
    clear_prefetched_upgrade_at(Path::new(PREFETCHED_UPGRADE));
}

fn write_prefetched_upgrade_at(path: &Path, record: &PrefetchedUpgradeRecord) -> Result<()> {
    let parent = path
        .parent()
        .context("pre-fetched upgrade path has no parent directory")?;
    fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    let mut bytes = serde_json::to_vec_pretty(record)?;
    bytes.push(b'\n');
    let mut temp = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("creating temporary file in {}", parent.display()))?;
    temp.write_all(&bytes)?;
    temp.as_file()
        .set_permissions(fs::Permissions::from_mode(0o644))?;
    temp.as_file().sync_all()?;
    temp.persist(path)
        .map_err(|error| error.error)
        .with_context(|| format!("persisting {}", path.display()))?;
    Ok(())
}

fn clear_prefetched_upgrade_at(path: &Path) {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            eprintln!(
                "Warning: could not remove pre-fetched upgrade marker {}: {error}",
                path.display()
            );
        }
    }
}

fn current_catalog_pins(image: &Image, settings: &Settings) -> Option<BTreeMap<String, String>> {
    let publishers = image.publishers().ok()?;
    let release_pins = image.release_pins(&publishers, settings).ok()?;
    let mut pins = BTreeMap::new();
    for publisher in publishers.as_slice() {
        if let Some(pin) = release_pins.get(&publisher.name) {
            pins.insert(publisher.name.clone(), pin.sha256.clone());
        } else if let Ok(hash) = crate::repo::read_current(&publisher.repo) {
            pins.insert(publisher.name.clone(), hash);
        }
    }
    Some(pins)
}

fn read_prefetched_upgrade_at(
    path: &Path,
    settings: &Settings,
    catalogs: &BTreeMap<String, String>,
) -> Option<PrefetchedUpgrade> {
    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    let file = File::from(fd);
    let metadata = file.metadata().ok()?;
    if !metadata.is_file()
        || metadata.uid() != settings.uid
        || (metadata.mode() & 0o022) != 0
        || metadata.len() > MAX_PREFETCHED_UPGRADE_BYTES
    {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_PREFETCHED_UPGRADE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_PREFETCHED_UPGRADE_BYTES {
        return None;
    }
    let record: PrefetchedUpgradeRecord = serde_json::from_slice(&bytes).ok()?;
    record.into_summary(settings, catalogs)
}

fn prefetched_upgrade_summary(changes: &[PackageChange]) -> String {
    let mut updated = 0usize;
    let mut installed = 0usize;
    let mut removed = 0usize;
    for package in changes {
        match (&package.from, &package.to) {
            (Some(_), Some(_)) => updated += 1,
            (None, Some(_)) => installed += 1,
            (Some(_), None) => removed += 1,
            (None, None) => {}
        }
    }
    let mut parts = Vec::new();
    for (count, verb) in [
        (updated, "updated"),
        (installed, "installed"),
        (removed, "removed"),
    ] {
        if count == 0 {
            continue;
        }
        if parts.is_empty() {
            let noun = if count == 1 { "package" } else { "packages" };
            parts.push(format!("{count} {noun} {verb}"));
        } else {
            parts.push(format!("{count} {verb}"));
        }
    }
    if parts.is_empty() {
        "system configuration update".into()
    } else {
        parts.join(", ")
    }
}

/// Ask systemd to merge /etc into the activated trial at shutdown.
///
/// The merge only runs for a trial whose fallback is the running root, so
/// the request is harmless elsewhere, such as on an installer.
pub(crate) fn arm_finalize() {
    let result = fs::create_dir_all("/run/cps").and_then(|()| fs::write(FINALIZE_FLAG, b""));
    if let Err(error) = result {
        eprintln!(
            "Warning: could not request the /etc merge at shutdown ({FINALIZE_FLAG}: {error}). \
             Run `cps boot finalize-trial --arm`, or local changes made before the reboot \
             stay out of the trial"
        );
    }
}

/// Describe why prune removed an environment.
pub(crate) fn removal_label(kind: BootRemoval) -> &'static str {
    match kind {
        BootRemoval::Retiring => "retiring boot environment",
        BootRemoval::FailedTrial => "failed trial",
        BootRemoval::AbandonedTrial => "abandoned trial",
        BootRemoval::KnownGood => "old boot environment",
    }
}

const POWER_SUPPLY_SYSFS: &str = "/sys/class/power_supply";

/// Whether the host is currently running on AC / external power.
///
/// Device-scoped supplies (such as wireless peripherals) are ignored, any
/// online external supply means AC power, and systems without power supply
/// class entries (desktops, servers, VMs) are treated as on AC power.
pub(crate) fn on_ac_power() -> Result<bool> {
    on_ac_power_in(Path::new(POWER_SUPPLY_SYSFS))
}

fn on_ac_power_in(dir: &Path) -> Result<bool> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error).with_context(|| format!("reading {}", dir.display())),
    };
    let mut found_offline_external = false;
    let mut found_discharging_battery = false;
    for entry in entries {
        let entry = entry.with_context(|| format!("reading {}", dir.display()))?;
        let path = entry.path();
        if let Ok(scope) = fs::read_to_string(path.join("scope"))
            && scope.trim() == "Device"
        {
            continue;
        }
        let Ok(kind) = fs::read_to_string(path.join("type")) else {
            continue;
        };
        if kind.trim() == "Battery" {
            if let Ok(status) = fs::read_to_string(path.join("status"))
                && status.trim() == "Discharging"
            {
                found_discharging_battery = true;
            }
            continue;
        }
        if let Ok(online) = fs::read_to_string(path.join("online")) {
            match online.trim() {
                "1" => return Ok(true),
                "0" => found_offline_external = true,
                _ => {}
            }
        }
    }
    if found_offline_external {
        return Ok(false);
    }
    Ok(!found_discharging_battery)
}

/// Whether systemd-logind currently reports active interactive user sessions.
pub(crate) fn has_active_user_sessions() -> Result<bool> {
    crate::systemd::has_active_user_sessions()
}

fn fresh(path: &Path) -> bool {
    fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age < Duration::from_secs(3600))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refused_restage_timer_leaves_nothing_scheduled() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let flag = dir.path().join("cps/restage-pending");
        // A masked cps-restage.timer refuses the restart.
        assert!(!arm_restage_at(&flag, || false));
        assert!(!flag.exists());
        assert!(arm_restage_at(&flag, || true));
        assert!(flag.exists());
        Ok(())
    }

    #[test]
    fn update_report_distinguishes_rollout_deferral_from_a_blocker() -> Result<()> {
        let deferred = PhasedUpdateDeferred {
            publisher: "canopa".into(),
            profile: "desktop".into(),
            catalog: "a".repeat(64),
            percentage: 10,
            cohort: 30,
        };
        let report = UpdateReport::from_plan(
            Err(deferred.clone().into()),
            Vec::new(),
            Vec::new(),
            BTreeSet::new(),
            None,
            None,
        );
        assert_eq!(report.status, UpdateStatus::Deferred);
        assert!(report.blockers.is_empty());
        assert_eq!(report.reboot_required, Some(false));
        let json = serde_json::to_value(report)?;
        assert_eq!(json["status"], "deferred");
        assert_eq!(json["phased_update"], serde_json::to_value(deferred)?);
        Ok(())
    }

    #[test]
    fn update_report_marks_live_only_deferrals_deferred_and_freezes_blocked() -> Result<()> {
        let f = tempfile::tempdir()?;
        let root = f.path().join("img");
        let repo = f.path().join("repo");
        let private = f.path().join("private.der");
        let random = aws_lc_rs::rand::SystemRandom::new();
        let key =
            aws_lc_rs::signature::Ed25519KeyPair::generate_pkcs8(&random).expect("generate key");
        fs::write(&private, key.as_ref())?;
        let trust = crate::init_trust(&repo, "canopa", &private, None)?;
        let proto = f.path().join("proto");
        fs::create_dir(&proto)?;
        let manifest = f.path().join("manifest.kdl");
        fs::write(
            &manifest,
            "schema-version 1 kind=\"package-manifest\"\npackage \"test/noop\" publisher=\"canopa\" version=\"1.0.0-0\" {}\n",
        )?;
        crate::publish(&repo, &proto, &manifest, &private)?;
        crate::create_image(
            &root,
            &repo,
            "canopa",
            &trust,
            "x86_64",
            crate::ImagePolicy::default(),
        )?;
        let noop = crate::plan(&root, Request::Update)?;
        let stage = BTreeSet::new();
        let v1: crate::model::Version = "1.0.0-0".parse()?;
        let v2: crate::model::Version = "2.0.0-0".parse()?;

        let live_deferred = HeldBackUpdate {
            name: "core/kernel".into(),
            publisher: "canopa".into(),
            installed: v1.clone(),
            available: v2.clone(),
            selected: Some(v1.clone()),
            reason: "Requires a reboot; omitted by --live-only".into(),
            live_only: true,
        };
        let report = UpdateReport::from_plan(
            Ok(Change::from_plan(noop.clone(), &stage)),
            vec![live_deferred],
            Vec::new(),
            BTreeSet::new(),
            None,
            None,
        );
        assert_eq!(report.status, UpdateStatus::Deferred);
        assert_eq!(report.reboot_required, Some(false));

        let frozen = HeldBackUpdate {
            name: "apps/frozen".into(),
            publisher: "canopa".into(),
            installed: v1.clone(),
            available: v2.clone(),
            selected: Some(v1.clone()),
            reason: "apps/frozen is frozen at 1.0.0-0".into(),
            live_only: false,
        };
        let mixed = UpdateReport::from_plan(
            Ok(Change::from_plan(noop, &stage)),
            vec![
                HeldBackUpdate {
                    name: "core/kernel".into(),
                    publisher: "canopa".into(),
                    installed: v1.clone(),
                    available: v2,
                    selected: Some(v1),
                    reason: "Requires a reboot; omitted by --live-only".into(),
                    live_only: true,
                },
                frozen,
            ],
            Vec::new(),
            BTreeSet::new(),
            None,
            None,
        );
        assert_eq!(mixed.status, UpdateStatus::Blocked);
        Ok(())
    }

    #[test]
    fn update_report_and_plan_comparison_detect_matching_auto_staged_trial() -> Result<()> {
        let f = tempfile::tempdir()?;
        let root = f.path().join("img");
        let staged = f.path().join("staged");
        let repo = f.path().join("repo");
        let private = f.path().join("private.der");
        let random = aws_lc_rs::rand::SystemRandom::new();
        let key =
            aws_lc_rs::signature::Ed25519KeyPair::generate_pkcs8(&random).expect("generate key");
        fs::write(&private, key.as_ref())?;
        let trust = crate::init_trust(&repo, "canopa", &private, None)?;
        let proto = f.path().join("proto");
        fs::create_dir_all(proto.join("usr/share/demo"))?;
        let manifest = f.path().join("manifest.kdl");
        let publish_ver = |ver: &str, body: &str| -> Result<()> {
            fs::write(proto.join("usr/share/demo/ver"), body)?;
            fs::write(
                &manifest,
                format!(
                    "schema-version 1 kind=\"package-manifest\"\npackage \"core/demo\" publisher=\"canopa\" version={ver:?} requires-reboot=#true {{\n    file \"usr/share/demo/ver\" mode=\"0644\"\n}}\n"
                ),
            )?;
            crate::publish(&repo, &proto, &manifest, &private)?;
            Ok(())
        };
        publish_ver("1.0.0-0", "v1")?;
        crate::create_image(
            &root,
            &repo,
            "canopa",
            &trust,
            "x86_64",
            crate::ImagePolicy::default(),
        )?;
        let install = crate::plan(
            &root,
            Request::Install {
                packages: vec!["core/demo".into()],
            },
        )?;
        crate::apply(&root, &install)?;

        // Publish a reboot-requiring upgrade and stage it as a Change (recording SystemMode::Staged).
        publish_ver("2.0.0-0", "v2")?;
        let stage = BTreeSet::new();
        let change_v2 = Change::from_plan(crate::plan(&root, Request::Update)?, &stage);
        assert!(change_v2.boot_reason().is_some());
        let trial_id = crate::boot::stage_directory_copy(&root, &staged, change_v2.saved_plan())?;
        let staged_image = Image::open_query(&staged)?;

        // Same plan matches the staged trial.
        let replanned_v2 = Change::from_plan(crate::plan(&root, Request::Update)?, &stage);
        assert!(trial_matches_plan(
            &staged_image,
            replanned_v2.saved_plan()
        )?);

        // UpdateReport with a matching staged trial reports UpToDate + reboot_required + staged_trial.
        let report = UpdateReport::from_plan(
            Ok(replanned_v2),
            Vec::new(),
            Vec::new(),
            BTreeSet::new(),
            Some(trial_id.clone()),
            None,
        );
        assert_eq!(report.status, UpdateStatus::UpToDate);
        assert!(report.changes.is_empty());
        assert_eq!(report.reboot_required, Some(true));
        assert!(report.reboot_reason.is_some());
        assert_eq!(report.staged_trial.as_deref(), Some(trial_id.as_str()));
        let json = serde_json::to_value(&report)?;
        assert_eq!(json["status"], "up_to_date");
        assert_eq!(json["staged_trial"], trial_id);

        // Publishing a newer staged version produces a different plan ID that does NOT match.
        publish_ver("3.0.0-0", "v3")?;
        let change_v3 = Change::from_plan(crate::plan(&root, Request::Update)?, &stage);
        assert!(!trial_matches_plan(&staged_image, change_v3.saved_plan())?);
        Ok(())
    }

    #[test]
    fn on_ac_power_handles_desktops_laptops_usb_c_and_peripheral_batteries() -> Result<()> {
        let dir = tempfile::tempdir()?;
        // Missing directory (server / VM without power_supply) -> AC.
        assert!(on_ac_power_in(&dir.path().join("missing"))?);
        // Empty directory -> AC.
        let empty = dir.path().join("empty");
        fs::create_dir(&empty)?;
        assert!(on_ac_power_in(&empty)?);

        // Desktop with only a discharging wireless mouse battery (scope=Device) -> AC.
        let mouse_only = dir.path().join("mouse-only");
        fs::create_dir_all(mouse_only.join("hidpp_battery_0"))?;
        fs::write(mouse_only.join("hidpp_battery_0/scope"), "Device\n")?;
        fs::write(mouse_only.join("hidpp_battery_0/type"), "Battery\n")?;
        fs::write(mouse_only.join("hidpp_battery_0/status"), "Discharging\n")?;
        assert!(on_ac_power_in(&mouse_only)?);

        // Laptop on battery -> not on AC.
        let on_battery = dir.path().join("on-battery");
        fs::create_dir_all(on_battery.join("AC"))?;
        fs::write(on_battery.join("AC/type"), "Mains\n")?;
        fs::write(on_battery.join("AC/online"), "0\n")?;
        fs::create_dir_all(on_battery.join("BAT0"))?;
        fs::write(on_battery.join("BAT0/type"), "Battery\n")?;
        fs::write(on_battery.join("BAT0/status"), "Discharging\n")?;
        assert!(!on_ac_power_in(&on_battery)?);

        // Laptop plugged in via USB-C while barrel Mains is offline -> AC.
        fs::create_dir_all(on_battery.join("ucsi-source-psy"))?;
        fs::write(on_battery.join("ucsi-source-psy/type"), "USB\n")?;
        fs::write(on_battery.join("ucsi-source-psy/online"), "1\n")?;
        assert!(on_ac_power_in(&on_battery)?);

        // Laptop exposing only a battery entry -> respects status.
        let bat_only = dir.path().join("bat-only");
        fs::create_dir_all(bat_only.join("BAT0"))?;
        fs::write(bat_only.join("BAT0/type"), "Battery\n")?;
        fs::write(bat_only.join("BAT0/status"), "Discharging\n")?;
        assert!(!on_ac_power_in(&bat_only)?);
        fs::write(bat_only.join("BAT0/status"), "Charging\n")?;
        assert!(on_ac_power_in(&bat_only)?);
        Ok(())
    }

    #[test]
    fn payload_cache_status_and_update_report_track_cached_missing_and_corrupt_blobs() -> Result<()>
    {
        let f = tempfile::tempdir()?;
        let root = f.path().join("img");
        let repo = f.path().join("repo");
        let private = f.path().join("private.der");
        let random = aws_lc_rs::rand::SystemRandom::new();
        let key =
            aws_lc_rs::signature::Ed25519KeyPair::generate_pkcs8(&random).expect("generate key");
        fs::write(&private, key.as_ref())?;
        let trust = crate::init_trust(&repo, "canopa", &private, None)?;
        let proto = f.path().join("proto");
        fs::create_dir_all(proto.join("usr/share/demo"))?;
        let manifest = f.path().join("manifest.kdl");
        let publish_ver = |ver: &str, body: &str| -> Result<()> {
            fs::write(proto.join("usr/share/demo/a"), body)?;
            // Second file with identical content verifies deduplication.
            fs::write(proto.join("usr/share/demo/b"), body)?;
            fs::write(
                &manifest,
                format!(
                    "schema-version 1 kind=\"package-manifest\"\n\
                     package \"core/demo\" publisher=\"canopa\" version={ver:?} requires-reboot=#true {{\n\
                         file \"usr/share/demo/a\" mode=\"0644\"\n\
                         file \"usr/share/demo/b\" mode=\"0644\"\n\
                     }}\n"
                ),
            )?;
            crate::publish(&repo, &proto, &manifest, &private)?;
            Ok(())
        };
        publish_ver("1.0.0-0", "v1-data")?;
        crate::create_image(
            &root,
            &repo,
            "canopa",
            &trust,
            "x86_64",
            crate::ImagePolicy::default(),
        )?;
        let install = crate::plan(
            &root,
            Request::Install {
                packages: vec!["core/demo".into()],
            },
        )?;
        crate::apply(&root, &install)?;

        let payload = "v2-payload-bytes";
        publish_ver("2.0.0-0", payload)?;
        let mut held_back = Vec::new();
        let (plan, next) = inspect_update_with_state(
            &root,
            UpdateDiagnostics {
                held_back: &mut held_back,
                explain: None,
                advisories: None,
            },
            UpdateSelection::default(),
        )?;
        let hash = next
            .paths
            .get("usr/share/demo/a")
            .and_then(|managed| match &managed.node {
                crate::model::Node::File { sha256, .. } => Some(sha256.clone()),
                _ => None,
            })
            .context("expected planned file digest")?;
        let blob_path = repo.join("blobs").join(&hash);
        let original = fs::read(&blob_path)?;

        // Blob present and valid in cache -> cached, 0 bytes remaining.
        let cached = payload_cache_status(&plan, &next)?;
        assert_eq!(
            cached,
            PayloadCacheStatus {
                payloads_cached: true,
                download_bytes: 0,
            }
        );

        // Missing blob -> not cached, deduplicated byte count reported once.
        fs::remove_file(&blob_path)?;
        let missing = payload_cache_status(&plan, &next)?;
        assert_eq!(
            missing,
            PayloadCacheStatus {
                payloads_cached: false,
                download_bytes: payload.len() as u64,
            }
        );

        // Corrupt blob of identical length -> still reported as not cached.
        fs::write(&blob_path, "x".repeat(payload.len()))?;
        let corrupt = payload_cache_status(&plan, &next)?;
        assert_eq!(
            corrupt,
            PayloadCacheStatus {
                payloads_cached: false,
                download_bytes: payload.len() as u64,
            }
        );

        // Restoring the verified blob flips readiness back to cached.
        fs::write(&blob_path, &original)?;
        let restored = payload_cache_status(&plan, &next)?;
        assert_eq!(
            restored,
            PayloadCacheStatus {
                payloads_cached: true,
                download_bytes: 0,
            }
        );

        // UpdateReport includes cache readiness for UpdatesAvailable and omits it when UpToDate.
        let stage = BTreeSet::new();
        let report_missing = UpdateReport::from_plan(
            Ok(Change::from_plan(plan.clone(), &stage)),
            Vec::new(),
            Vec::new(),
            BTreeSet::new(),
            None,
            Some(missing),
        );
        assert_eq!(report_missing.status, UpdateStatus::UpdatesAvailable);
        assert_eq!(report_missing.payloads_cached, Some(false));
        assert_eq!(report_missing.download_bytes, Some(payload.len() as u64));
        let json = serde_json::to_value(&report_missing)?;
        assert_eq!(json["payloads_cached"], false);
        assert_eq!(json["download_bytes"], payload.len() as u64);

        let report_cached = UpdateReport::from_plan(
            Ok(Change::from_plan(plan.clone(), &stage)),
            Vec::new(),
            Vec::new(),
            BTreeSet::new(),
            None,
            Some(restored),
        );
        assert_eq!(report_cached.payloads_cached, Some(true));
        assert_eq!(report_cached.download_bytes, Some(0));

        let report_staged = UpdateReport::from_plan(
            Ok(Change::from_plan(plan, &stage)),
            Vec::new(),
            Vec::new(),
            BTreeSet::new(),
            Some("cps-trial-2".into()),
            Some(restored),
        );
        assert_eq!(report_staged.status, UpdateStatus::UpToDate);
        assert_eq!(report_staged.payloads_cached, None);
        assert_eq!(report_staged.download_bytes, None);
        let staged_json = serde_json::to_value(&report_staged)?;
        assert!(staged_json.get("payloads_cached").is_none());
        assert!(staged_json.get("download_bytes").is_none());
        Ok(())
    }

    #[test]
    fn prefetched_upgrade_marker_persists_world_readable_and_expires_on_state_change() -> Result<()>
    {
        let f = tempfile::tempdir()?;
        let root = f.path().join("img");
        let repo = f.path().join("repo");
        let private = f.path().join("private.der");
        let random = aws_lc_rs::rand::SystemRandom::new();
        let key =
            aws_lc_rs::signature::Ed25519KeyPair::generate_pkcs8(&random).expect("generate key");
        fs::write(&private, key.as_ref())?;
        let trust = crate::init_trust(&repo, "canopa", &private, None)?;
        let proto = f.path().join("proto");
        fs::create_dir_all(proto.join("usr/share/demo"))?;
        let manifest = f.path().join("manifest.kdl");
        let publish_ver = |ver: &str, body: &str| -> Result<()> {
            fs::write(proto.join("usr/share/demo/ver"), body)?;
            fs::write(
                &manifest,
                format!(
                    "schema-version 1 kind=\"package-manifest\"\n\
                     package \"core/demo\" publisher=\"canopa\" version={ver:?} requires-reboot=#true {{\n\
                         file \"usr/share/demo/ver\" mode=\"0644\"\n\
                     }}\n"
                ),
            )?;
            crate::publish(&repo, &proto, &manifest, &private)?;
            Ok(())
        };
        publish_ver("1.0.0-0", "v1")?;
        crate::create_image(
            &root,
            &repo,
            "canopa",
            &trust,
            "x86_64",
            crate::ImagePolicy::default(),
        )?;
        let install = crate::plan(
            &root,
            Request::Install {
                packages: vec!["core/demo".into()],
            },
        )?;
        crate::apply(&root, &install)?;
        publish_ver("2.0.0-0", "v2")?;

        let image = Image::open_query(&root)?;
        let settings = image.settings()?;
        let catalogs =
            current_catalog_pins(&image, &settings).context("expected current catalog pins")?;
        let stage = BTreeSet::new();
        let change = Change::from_plan(crate::plan(&root, Request::Update)?, &stage);
        let record = PrefetchedUpgradeRecord::from_change(&change);
        assert_eq!(record.catalogs, catalogs);
        let marker = f.path().join("var/lib/cps/prefetched-upgrade.json");
        write_prefetched_upgrade_at(&marker, &record)?;

        let mode = fs::symlink_metadata(&marker)?.mode() & 0o777;
        assert_eq!(mode, 0o644);

        let loaded = read_prefetched_upgrade_at(&marker, &settings, &catalogs)
            .context("expected valid pre-fetched upgrade marker")?;
        assert_eq!(loaded.base_revision, settings.revision);
        assert_eq!(loaded.packages, 1);
        assert_eq!(loaded.summary, "1 package updated");
        assert!(loaded.reboot_required);
        assert!(
            loaded
                .reboot_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("core/demo"))
        );

        // Stale revision, image ID, publisher generation, or catalog pins are ignored.
        let mut stale_rev = settings.clone();
        stale_rev.revision += 1;
        assert!(read_prefetched_upgrade_at(&marker, &stale_rev, &catalogs).is_none());

        let mut stale_id = settings.clone();
        stale_id.id = "different-image".into();
        assert!(read_prefetched_upgrade_at(&marker, &stale_id, &catalogs).is_none());

        let mut stale_pub = settings.clone();
        stale_pub.publisher_generation += 1;
        assert!(read_prefetched_upgrade_at(&marker, &stale_pub, &catalogs).is_none());

        // Publishing a newer catalog invalidates the marker once refreshed.
        publish_ver("3.0.0-0", "v3")?;
        let refreshed_catalogs =
            current_catalog_pins(&image, &settings).context("expected refreshed catalog pins")?;
        assert_ne!(refreshed_catalogs, catalogs);
        assert!(read_prefetched_upgrade_at(&marker, &settings, &refreshed_catalogs).is_none());

        // Group-writable files and symlinks are rejected.
        fs::set_permissions(&marker, fs::Permissions::from_mode(0o664))?;
        assert!(read_prefetched_upgrade_at(&marker, &settings, &catalogs).is_none());
        fs::set_permissions(&marker, fs::Permissions::from_mode(0o644))?;
        assert!(read_prefetched_upgrade_at(&marker, &settings, &catalogs).is_some());

        let symlink = f.path().join("symlink.json");
        std::os::unix::fs::symlink(&marker, &symlink)?;
        assert!(read_prefetched_upgrade_at(&symlink, &settings, &catalogs).is_none());

        // Corrupt JSON or unsupported format version returns None cleanly.
        let corrupt = f.path().join("corrupt.json");
        fs::write(&corrupt, "{not valid json")?;
        fs::set_permissions(&corrupt, fs::Permissions::from_mode(0o644))?;
        assert!(read_prefetched_upgrade_at(&corrupt, &settings, &catalogs).is_none());

        let mut bad_format = record.clone();
        bad_format.format = 99;
        let bad_format_path = f.path().join("bad-format.json");
        write_prefetched_upgrade_at(&bad_format_path, &bad_format)?;
        assert!(read_prefetched_upgrade_at(&bad_format_path, &settings, &catalogs).is_none());

        // Clearing removes the marker cleanly and is idempotent.
        clear_prefetched_upgrade_at(&marker);
        assert!(!marker.exists());
        assert!(read_prefetched_upgrade_at(&marker, &settings, &catalogs).is_none());
        clear_prefetched_upgrade_at(&marker);
        Ok(())
    }

    #[test]
    fn prefetched_upgrade_summary_formats_change_counts() {
        let pkg = |from: Option<&str>, to: Option<&str>| PackageChange {
            name: "test/pkg".into(),
            publisher: None,
            from: from.map(str::to_owned),
            to: to.map(str::to_owned),
            requires_reboot: false,
        };
        assert_eq!(
            prefetched_upgrade_summary(&[]),
            "system configuration update"
        );
        assert_eq!(
            prefetched_upgrade_summary(&[pkg(Some("1"), Some("2"))]),
            "1 package updated"
        );
        assert_eq!(
            prefetched_upgrade_summary(&[
                pkg(Some("1"), Some("2")),
                pkg(Some("1"), Some("2")),
                pkg(None, Some("1")),
                pkg(Some("1"), None),
            ]),
            "2 packages updated, 1 installed, 1 removed"
        );
        assert_eq!(
            prefetched_upgrade_summary(&[pkg(None, Some("1")), pkg(None, Some("2"))]),
            "2 packages installed"
        );
        assert_eq!(
            prefetched_upgrade_summary(&[pkg(Some("1"), None)]),
            "1 package removed"
        );
    }
}
