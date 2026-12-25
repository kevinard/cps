mod catalogs;
mod config;
pub(crate) mod freeze;
mod intent;
mod order;
pub(crate) mod paths;
mod rename;
mod repair;
mod resolve;
mod update;

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::{
    boot::kernel::{self, Artifacts},
    image::{
        CONFIG_UPDATES_DIRECTORY, IMAGE_FORMAT, Image, Installed, Managed, ProfileIntent,
        ReleaseIdentity, STATE_DIRECTORY, Settings, State, history::TransactionDetails,
        lock::ImageLock, publisher_generation_is_initial, root::Root,
    },
    model::{
        Node, PackageSpec, Selection, digest, facet_pattern_covers, package_pattern_matches,
        validate_name, validate_package_pattern, validate_publisher,
    },
    repo::{BuildReceipt, PackageInfo, Published, ReleaseAdvisory, ReleaseProfile},
    systemd::{self, Action as SystemdAction},
    triggers::{self, TriggerRun},
};

pub(crate) use catalogs::{CandidateSet, ProfileUpdate, claim_source};
pub(crate) use config::{
    ConfigChoice, ConfigState, config_diff_inputs, config_status, list_config_updates,
    saved_diff_inputs,
};
pub(crate) use freeze::{FreezeChange, FrozenPackage, list_freezes};
pub(crate) use intent::{IntentChange, MarkChoice};
use order::WriteOrder;
pub(crate) use paths::{
    check_directory, choose_mediators, effective_paths, hardlink_groups, mediator_offers,
    resolve_facets, select_paths,
};
pub(crate) use rename::Renames;
pub(crate) use resolve::{
    Candidates, Retention, check as check_dependencies, resolve as resolve_packages,
};
pub(crate) use update::{
    HeldBackUpdate, PhasedUpdateDeferred, ReleaseEligibility, ReleaseTarget, release_target,
};

fn is_config_update(path: &str) -> bool {
    path.strip_prefix(CONFIG_UPDATES_DIRECTORY)
        .is_some_and(|rest| rest.starts_with('/'))
}

const PLAN_FORMAT: u32 = 1;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Request {
    Install {
        packages: Vec<String>,
    },
    InstallBuildDeps {
        packages: Vec<String>,
    },
    ExactInstall {
        packages: Vec<String>,
    },
    InstallProfile,
    InstallLock {
        lock: Box<ImageLock>,
    },
    Mark {
        choice: MarkChoice,
        packages: Vec<String>,
    },
    Freeze {
        packages: Vec<String>,
        reason: Option<String>,
    },
    Unfreeze {
        packages: Vec<String>,
    },
    Remove {
        packages: Vec<String>,
    },
    Autoremove,
    /// Set (`Some`) or reset (`None`) image-wide `FACET` and per-package `PACKAGE:FACET`
    /// rules, reusing the installed manifests.
    ChangeFacet {
        facets: BTreeMap<String, Option<bool>>,
        /// Apply the per-package rules to each package's installed dependency closure.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        with_dependencies: bool,
    },
    /// Set or unset non-architecture variants, reusing the installed manifests.
    ChangeVariant {
        variants: BTreeMap<String, Option<String>>,
    },
    SetMediator {
        group: String,
        provider: Option<String>,
    },
    Repair {
        packages: Vec<String>,
    },
    RepairPaths {
        paths: Vec<String>,
    },
    Revert {
        paths: Vec<String>,
    },
    ResolveConfig {
        path: String,
        take: ConfigChoice,
    },
    /// Run named `PACKAGE:NAME` triggers, and those that watch their
    /// outputs, without changing packages.
    RunTriggers {
        triggers: Vec<String>,
    },
    Update,
    UpdateProfile,
}

/// The properties of a request. Each method lists every variant, so a new
/// request must state each property instead of defaulting to `false`.
impl Request {
    /// Whether the running system can apply this request. Provisioning a
    /// release profile or a lock only makes sense for a new, empty image.
    pub(crate) fn applies_live(&self) -> bool {
        match self {
            Self::InstallProfile | Self::InstallLock { .. } => false,
            Self::Install { .. }
            | Self::InstallBuildDeps { .. }
            | Self::ExactInstall { .. }
            | Self::Mark { .. }
            | Self::Freeze { .. }
            | Self::Unfreeze { .. }
            | Self::Remove { .. }
            | Self::Autoremove
            | Self::ChangeFacet { .. }
            | Self::ChangeVariant { .. }
            | Self::SetMediator { .. }
            | Self::Repair { .. }
            | Self::RepairPaths { .. }
            | Self::Revert { .. }
            | Self::ResolveConfig { .. }
            | Self::RunTriggers { .. }
            | Self::Update
            | Self::UpdateProfile => true,
        }
    }

    /// Whether the request restores package files on a root that fails
    /// verification, rather than moving to a new composition.
    pub(crate) fn is_recovery(&self) -> bool {
        match self {
            Self::Repair { .. } | Self::RepairPaths { .. } | Self::Revert { .. } => true,
            Self::Install { .. }
            | Self::InstallBuildDeps { .. }
            | Self::ExactInstall { .. }
            | Self::InstallProfile
            | Self::InstallLock { .. }
            | Self::Mark { .. }
            | Self::Freeze { .. }
            | Self::Unfreeze { .. }
            | Self::Remove { .. }
            | Self::Autoremove
            | Self::ChangeFacet { .. }
            | Self::ChangeVariant { .. }
            | Self::SetMediator { .. }
            | Self::ResolveConfig { .. }
            | Self::RunTriggers { .. }
            | Self::Update
            | Self::UpdateProfile => false,
        }
    }

    /// Whether applying the request requires an image without drift.
    /// Recovery repairs drift, and resolving configuration touches only the
    /// path it resolves.
    pub(crate) fn checks_drift(&self) -> bool {
        match self {
            Self::Repair { .. }
            | Self::RepairPaths { .. }
            | Self::Revert { .. }
            | Self::ResolveConfig { .. } => false,
            Self::Install { .. }
            | Self::InstallBuildDeps { .. }
            | Self::ExactInstall { .. }
            | Self::InstallProfile
            | Self::InstallLock { .. }
            | Self::Mark { .. }
            | Self::Freeze { .. }
            | Self::Unfreeze { .. }
            | Self::Remove { .. }
            | Self::Autoremove
            | Self::ChangeFacet { .. }
            | Self::ChangeVariant { .. }
            | Self::SetMediator { .. }
            | Self::RunTriggers { .. }
            | Self::Update
            | Self::UpdateProfile => true,
        }
    }

    /// Whether the request selects packages anew, so recommendations apply.
    pub(crate) fn selects_packages(&self) -> bool {
        match self {
            Self::Install { .. }
            | Self::InstallBuildDeps { .. }
            | Self::ExactInstall { .. }
            | Self::Update
            | Self::UpdateProfile
            | Self::Autoremove => true,
            Self::InstallProfile
            | Self::InstallLock { .. }
            | Self::Mark { .. }
            | Self::Freeze { .. }
            | Self::Unfreeze { .. }
            | Self::Remove { .. }
            | Self::ChangeFacet { .. }
            | Self::ChangeVariant { .. }
            | Self::SetMediator { .. }
            | Self::Repair { .. }
            | Self::RepairPaths { .. }
            | Self::Revert { .. }
            | Self::ResolveConfig { .. }
            | Self::RunTriggers { .. } => false,
        }
    }

    /// Whether the request changes which actions of the installed packages
    /// apply, so the image changes even with the same packages.
    pub(crate) fn changes_selection(&self) -> bool {
        match self {
            Self::ChangeFacet { .. } | Self::ChangeVariant { .. } | Self::SetMediator { .. } => {
                true
            }
            Self::Install { .. }
            | Self::InstallBuildDeps { .. }
            | Self::ExactInstall { .. }
            | Self::InstallProfile
            | Self::InstallLock { .. }
            | Self::Mark { .. }
            | Self::Freeze { .. }
            | Self::Unfreeze { .. }
            | Self::Remove { .. }
            | Self::Autoremove
            | Self::Repair { .. }
            | Self::RepairPaths { .. }
            | Self::Revert { .. }
            | Self::ResolveConfig { .. }
            | Self::RunTriggers { .. }
            | Self::Update
            | Self::UpdateProfile => false,
        }
    }

    /// Whether the request can change which ELF objects the image holds,
    /// so their dependencies are checked.
    pub(crate) fn changes_elf_objects(&self) -> bool {
        match self {
            Self::Install { .. }
            | Self::InstallBuildDeps { .. }
            | Self::ExactInstall { .. }
            | Self::Remove { .. }
            | Self::Autoremove
            | Self::ChangeFacet { .. }
            | Self::ChangeVariant { .. }
            | Self::SetMediator { .. }
            | Self::Update
            | Self::UpdateProfile => true,
            // A new image's profile or lock is checked when it is published,
            // and recovery restores files that the composition already had.
            Self::InstallProfile
            | Self::InstallLock { .. }
            | Self::Mark { .. }
            | Self::Freeze { .. }
            | Self::Unfreeze { .. }
            | Self::Repair { .. }
            | Self::RepairPaths { .. }
            | Self::Revert { .. }
            | Self::ResolveConfig { .. }
            | Self::RunTriggers { .. } => false,
        }
    }

    /// The mediator preferences and facet and variant policy that this
    /// request leaves, starting from `settings`. Planning and the check of a
    /// resumed plan both use it, so they cannot disagree.
    pub(crate) fn requested_selection(
        &self,
        settings: &crate::image::Settings,
    ) -> Result<(BTreeMap<String, String>, crate::model::ImagePolicy)> {
        let mut mediators = settings.mediators.clone();
        let mut policy = settings.policy();
        match self {
            Self::SetMediator { group, provider } => match provider {
                Some(provider) => {
                    mediators.insert(group.clone(), provider.clone());
                }
                None => {
                    mediators.remove(group);
                }
            },
            Self::InstallLock { lock } => mediators.clone_from(&lock.mediators),
            Self::ChangeFacet {
                facets,
                with_dependencies,
            } => policy.change_facets(facets, *with_dependencies)?,
            Self::ChangeVariant { variants } => policy.change_variants(variants)?,
            Self::Install { .. }
            | Self::InstallBuildDeps { .. }
            | Self::ExactInstall { .. }
            | Self::InstallProfile
            | Self::Mark { .. }
            | Self::Freeze { .. }
            | Self::Unfreeze { .. }
            | Self::Remove { .. }
            | Self::Autoremove
            | Self::Repair { .. }
            | Self::RepairPaths { .. }
            | Self::Revert { .. }
            | Self::ResolveConfig { .. }
            | Self::RunTriggers { .. }
            | Self::Update
            | Self::UpdateProfile => {}
        }
        Ok((mediators, policy))
    }

    /// Whether the request reads catalogs that a system command refreshes
    /// first.
    pub(crate) fn refreshes_catalogs(&self) -> bool {
        match self {
            Self::Install { .. }
            | Self::InstallBuildDeps { .. }
            | Self::ExactInstall { .. }
            | Self::Update => true,
            Self::InstallProfile
            | Self::InstallLock { .. }
            | Self::Mark { .. }
            | Self::Freeze { .. }
            | Self::Unfreeze { .. }
            | Self::Remove { .. }
            | Self::Autoremove
            | Self::ChangeFacet { .. }
            | Self::ChangeVariant { .. }
            | Self::SetMediator { .. }
            | Self::Repair { .. }
            | Self::RepairPaths { .. }
            | Self::Revert { .. }
            | Self::ResolveConfig { .. }
            | Self::RunTriggers { .. }
            | Self::UpdateProfile => false,
        }
    }

    /// The cps command that makes this request, as `cps history` shows it.
    pub(crate) fn operation(&self) -> &'static str {
        match self {
            Self::Install { .. } => "install",
            Self::InstallBuildDeps { .. } => "install --build-deps",
            Self::ExactInstall { .. } => "install --exact",
            Self::InstallProfile => "install --profile",
            Self::InstallLock { .. } => "install --lock",
            Self::Mark { .. } => "mark",
            Self::Freeze { .. } => "freeze",
            Self::Unfreeze { .. } => "unfreeze",
            Self::Remove { .. } => "remove",
            Self::Autoremove => "autoremove",
            Self::ChangeFacet { .. } => "facet set",
            Self::ChangeVariant { .. } => "variant set",
            Self::SetMediator { .. } => "mediator set",
            Self::Repair { .. } => "repair",
            Self::RepairPaths { .. } => "repair --path",
            Self::Revert { .. } => "revert",
            Self::ResolveConfig { .. } => "config resolve",
            Self::RunTriggers { .. } => "trigger run",
            Self::Update => "upgrade",
            Self::UpdateProfile => "upgrade (profile)",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Write {
    pub path: String,
    pub before: Option<Node>,
    pub after: Option<Node>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) detach: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) local_config: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) config_move: Option<ConfigMove>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConfigMove {
    pub(crate) from: String,
    pub(crate) local: Option<Node>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PackageChange {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publisher: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub requires_reboot: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Transfer {
    path: String,
    from: BTreeSet<String>,
    to: BTreeSet<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Plan {
    format: u32,
    /// Whether planning added recommended packages. Apply plans the request
    /// again with the same choice to check that the plan is still current.
    pub(crate) install_recommends: bool,
    pub(crate) image: String,
    pub(crate) base_revision: u64,
    #[serde(default, skip_serializing_if = "publisher_generation_is_initial")]
    publisher_generation: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    force_phased_update: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    git_updates: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    deferred_publishers: BTreeSet<String>,
    /// Whether this upgrade held back changes that require staging for reboot.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    live_only: bool,
    /// Configured `stage-package` names active when `live_only` filtered the plan,
    /// so saved-plan replay reproduces the exact same selection.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    live_only_stage_packages: BTreeSet<String>,
    /// Package name or `prefix/*` patterns excluded during planning, so
    /// saved-plan replay reproduces the exact same selection.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    excluded_packages: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) catalogs: BTreeMap<String, String>,
    /// Publishers whose pinned trust root the plan advances, which is work
    /// even when no package changes, such as after a publisher rotates a
    /// key and re-signs the same packages.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(crate) trust_updates: BTreeSet<String>,
    /// The signed release the plan applies, present only when its identity
    /// differs from the one the image records, which is work even when no
    /// package changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) release: Option<ReleaseIdentity>,
    pub(crate) request: Request,
    selected: BTreeMap<String, String>,
    package_changes: Vec<PackageChange>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) intent_changes: Vec<IntentChange>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) freeze_changes: Vec<FreezeChange>,
    /// Installed packages whose selected actions a facet or variant change alters.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    recomposed: BTreeSet<String>,
    transfers: Vec<Transfer>,
    preserved: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) config_update_revision: Option<u64>,
    pub(crate) writes: Vec<Write>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) systemd: Vec<SystemdAction>,
    /// Triggers to run after the files are written, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) triggers: Vec<TriggerRun>,
    /// Triggers whose generated paths the transaction removes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) retired_triggers: Vec<TriggerRun>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) kernel_install: Option<Artifacts>,
    payload_bytes: u64,
    /// How a plan saved on the running system runs there. Absent from plans
    /// for an image that `--root` names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) system: Option<SystemMode>,
}

/// How a saved plan changes the running system.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SystemMode {
    /// Change the running root in place.
    Live,
    /// Stage the change in a new trial boot environment.
    Staged,
    /// Prepare a verified recovery root for separate activation.
    Recovery,
}

impl Plan {
    pub(crate) fn is_recovery(&self) -> bool {
        self.request.is_recovery()
    }

    pub(crate) fn boot_reason(&self, stage_packages: &BTreeSet<String>) -> Option<String> {
        if self.kernel_install.is_some() {
            return Some("the transaction changes the boot kernel or initramfs".into());
        }
        if !self.git_updates.is_empty() {
            return Some("the transaction updates a tracked Git commit".into());
        }
        if let Some(change) = self
            .package_changes
            .iter()
            .find(|change| change.requires_reboot)
        {
            let package = change.publisher.as_ref().map_or_else(
                || change.name.clone(),
                |publisher| format!("cps://{publisher}/{}", change.name),
            );
            return Some(format!(
                "{package} declares requires-reboot in its manifest"
            ));
        }
        if let Some(change) = self
            .package_changes
            .iter()
            .find(|change| stage_packages.contains(&change.name))
        {
            return Some(format!("{} is configured for staged changes", change.name));
        }
        if let Some(trigger) = self
            .triggers
            .iter()
            .chain(&self.retired_triggers)
            .find(|trigger| trigger.boot)
        {
            return Some(format!(
                "trigger {} generates boot artifacts",
                trigger.label()
            ));
        }
        self.writes
            .iter()
            .find(|write| write.boot_sensitive())
            .map(|write| format!("the transaction changes {}", write.path))
    }

    /// Whether applying the plan changes the image, including settings such
    /// as freezes, rules, and preferences that leave every file alone.
    pub(crate) fn changes_image(&self) -> bool {
        self.has_changes()
            || !self.trust_updates.is_empty()
            || self.release.is_some()
            || !self.freeze_changes.is_empty()
            || !self.recomposed.is_empty()
            || self.config_update_revision.is_some()
            || self.request.changes_selection()
    }

    pub(crate) fn has_changes(&self) -> bool {
        !self.package_changes.is_empty()
            || !self.intent_changes.is_empty()
            || !self.writes.is_empty()
            || !self.systemd.is_empty()
            || !self.triggers.is_empty()
            || !self.retired_triggers.is_empty()
            || self.kernel_install.is_some()
    }

    /// Whether to back up the running root before applying the plan live.
    ///
    /// A repair or revert restores package files on a root that fails
    /// verification, so its snapshot could not boot as known-good. Resolving
    /// a configuration update changes at most one file under `/etc`, and
    /// keeps the revision that a backup is named after.
    pub(crate) fn needs_backup(&self) -> bool {
        self.has_changes() && !self.is_recovery() && self.config_update_revision.is_none()
    }

    pub(crate) fn deferred_publishers(&self) -> &BTreeSet<String> {
        &self.deferred_publishers
    }

    pub(crate) fn package_changes(&self) -> &[PackageChange] {
        &self.package_changes
    }

    fn with_selection(
        settings: &Settings,
        request: Request,
        install_recommends: bool,
        installed: &BTreeMap<String, Installed>,
    ) -> Self {
        Self {
            format: PLAN_FORMAT,
            install_recommends,
            image: settings.id.clone(),
            base_revision: settings.revision,
            publisher_generation: settings.publisher_generation,
            force_phased_update: false,
            git_updates: Vec::new(),
            deferred_publishers: BTreeSet::new(),
            live_only: false,
            live_only_stage_packages: BTreeSet::new(),
            excluded_packages: BTreeSet::new(),
            catalogs: BTreeMap::new(),
            trust_updates: BTreeSet::new(),
            release: None,
            request,
            selected: installed
                .iter()
                .map(|(name, pkg)| (name.clone(), pkg.published.sha256.clone()))
                .collect(),
            package_changes: Vec::new(),
            intent_changes: Vec::new(),
            freeze_changes: Vec::new(),
            recomposed: BTreeSet::new(),
            transfers: Vec::new(),
            preserved: Vec::new(),
            config_update_revision: None,
            writes: Vec::new(),
            systemd: Vec::new(),
            triggers: Vec::new(),
            retired_triggers: Vec::new(),
            kernel_install: None,
            payload_bytes: 0,
            system: None,
        }
    }

    pub(crate) fn transaction_details(&self) -> TransactionDetails {
        TransactionDetails {
            format: crate::image::history::DETAILS_FORMAT,
            base_image: self.image.clone(),
            base_revision: self.base_revision,
            request: self.request.clone(),
            force_phased_update: self.force_phased_update,
            package_changes: self.package_changes.clone(),
            intent_changes: self.intent_changes.clone(),
            freeze_changes: self.freeze_changes.clone(),
            catalogs: self.catalogs.clone(),
            planned_path_changes: self
                .writes
                .iter()
                .filter(|write| write.before != write.after || write.detach)
                .count(),
            payload_bytes: self.payload_bytes,
            systemd_actions: self.systemd.len(),
            kernel_release: self
                .kernel_install
                .as_ref()
                .map(|artifacts| artifacts.kernel.release.clone()),
        }
    }

    pub(crate) fn summary(&self) -> String {
        let mut lines = vec![format!(
            "Image {} at revision {}",
            self.image, self.base_revision
        )];
        if let Request::SetMediator { group, provider } = &self.request {
            lines.push(match provider {
                Some(provider) => format!("Prefer {provider} for mediator {group}"),
                None => format!("Use the default provider for mediator {group}"),
            });
        }
        if self.force_phased_update {
            lines.push("Allow upgrade outside the phased rollout".into());
        }
        for publisher in &self.trust_updates {
            lines.push(format!("Advance the trusted catalog of {publisher}"));
        }
        if let Some(release) = &self.release {
            lines.push(format!(
                "Apply signed release {}/{} {}",
                release.publisher, release.profile, release.identity
            ));
        }
        for change in &self.package_changes {
            let name = change.publisher.as_ref().map_or_else(
                || change.name.clone(),
                |publisher| format!("cps://{publisher}/{}", change.name),
            );
            lines.push(match (&change.from, &change.to) {
                (Some(old), Some(new)) => format!("Update {name} {old} → {new}"),
                (None, Some(new)) => format!("Install {name} {new}"),
                (Some(old), None) => format!("Remove {name} {old}"),
                (None, None) => continue,
            });
        }
        if matches!(self.request, Request::Mark { .. }) && self.intent_changes.is_empty() {
            lines.push("Package requests already match the requested state".to_owned());
        }
        for change in &self.intent_changes {
            let mark = if change.requested {
                "locally requested"
            } else {
                "automatic"
            };
            lines.push(format!("Mark {} as {mark}", change.package));
        }
        if matches!(
            self.request,
            Request::Freeze { .. } | Request::Unfreeze { .. }
        ) && self.freeze_changes.is_empty()
        {
            lines.push("Package freezes already match the requested state".to_owned());
        }
        for change in &self.freeze_changes {
            lines.push(match &change.to {
                Some(frozen) => format!(
                    "Freeze {} at {}{}",
                    change.name,
                    frozen.version,
                    freeze::reason_suffix(frozen)
                ),
                None => format!("Unfreeze {}", change.name),
            });
        }
        let composition = match &self.request {
            Request::ChangeFacet {
                facets,
                with_dependencies,
            } => {
                for (name, value) in facets {
                    let scope = if *with_dependencies && name.contains(':') {
                        " with dependencies"
                    } else {
                        ""
                    };
                    lines.push(match value {
                        Some(value) => format!("Set facet {name}={value}{scope}"),
                        None => format!("Reset facet {name} to its default"),
                    });
                }
                true
            }
            Request::ChangeVariant { variants } => {
                for (name, value) in variants {
                    lines.push(match value {
                        Some(value) => format!("Set variant {name}={value}"),
                        None => format!("Unset variant {name}"),
                    });
                }
                true
            }
            _ => false,
        };
        if composition {
            for name in &self.recomposed {
                lines.push(format!("Recompose {name}"));
            }
            for write in &self.writes {
                if write.config_move.is_some() || is_config_update(&write.path) {
                    continue;
                }
                match (&write.before, &write.after) {
                    (None, Some(Node::Dir { .. } | Node::Hardlink { .. })) => (),
                    (None, Some(_)) => lines.push(format!("Add {}", write.path)),
                    (Some(Node::Dir { .. }), None) => (),
                    (Some(_), None) => lines.push(format!("Remove {}", write.path)),
                    (Some(before), Some(after)) if before != after => {
                        lines.push(format!("Replace {}", write.path));
                    }
                    _ => (),
                }
            }
        }
        for transfer in &self.transfers {
            lines.push(format!(
                "Transfer {} from {:?} to {:?}",
                transfer.path, transfer.from, transfer.to
            ));
        }
        for path in &self.preserved {
            lines.push(format!("Preserve local config {path}"));
        }
        for write in &self.writes {
            if let Some(migration) = &write.config_move {
                lines.push(format!("Move config {} to {}", migration.from, write.path));
            }
        }
        for write in self
            .writes
            .iter()
            .filter(|write| is_config_update(&write.path) && write.replaces_file())
        {
            lines.push(format!("Stage vendor config {:?}", write.path));
        }
        if let (Request::ResolveConfig { path, take }, Some(revision)) =
            (&self.request, self.config_update_revision)
        {
            match take {
                ConfigChoice::Local => lines.push(format!("Keep local config {path}")),
                ConfigChoice::Vendor => lines.push(format!(
                    "Install vendor config {path} from revision {revision}"
                )),
            }
        }
        if matches!(
            self.request,
            Request::Repair { .. } | Request::RepairPaths { .. }
        ) {
            for write in &self.writes {
                lines.push(format!("Repair {}", write.path));
            }
        }
        if matches!(self.request, Request::Revert { .. }) {
            for write in &self.writes {
                lines.push(format!("Restore vendor configuration {}", write.path));
            }
        }
        let transitions: Vec<_> = self
            .writes
            .iter()
            .filter(|write| write.transition().is_some())
            .collect();
        for write in &transitions {
            let kind = match &write.after {
                Some(Node::Dir { .. }) => "a directory".to_owned(),
                Some(Node::Symlink { target, .. }) => format!("a symbolic link to {target}"),
                Some(Node::Hardlink { target }) => format!("a hard link to {target}"),
                _ => "a file".to_owned(),
            };
            lines.push(format!("Replace {} with {kind}", write.path));
        }
        for write in self.writes.iter().filter(|write| {
            write.removes_directory()
                && !transitions
                    .iter()
                    .any(|transition| write.beneath(&transition.path))
        }) {
            lines.push(format!("Prune if empty {}", write.path));
        }
        for write in &self.writes {
            if write.local_config {
                lines.push(format!(
                    "Set package metadata on local config {}",
                    write.path
                ));
            }
            if let Some(target) = write.hardlink_target() {
                lines.push(format!("Link {} to {target}", write.path));
            }
            if write.detach {
                lines.push(format!(
                    "Detach {} from its old hard link group",
                    write.path
                ));
            }
            if write.replaces_file()
                && let Some(caps) = write.after.as_ref().and_then(Node::capabilities)
            {
                lines.push(format!("Set file capabilities on {} to {caps}", write.path));
            }
        }
        for effect in &self.systemd {
            lines.push(format!(
                "Offline systemd {} {}",
                effect.kind(),
                effect.name()
            ));
        }
        for trigger in &self.retired_triggers {
            lines.push(format!(
                "Remove paths generated by trigger {}",
                trigger.label()
            ));
        }
        for trigger in &self.triggers {
            lines.push(format!("Run trigger {}", trigger.label()));
        }
        if let Some(artifacts) = &self.kernel_install {
            lines.push(format!(
                "Prepare Linux {} with kernel-install",
                artifacts.kernel.release
            ));
        }
        lines.push(format!("{} payload bytes required", self.payload_bytes));
        lines.join("\n")
    }

    pub(crate) fn id(&self) -> Result<String> {
        ensure!(self.format == PLAN_FORMAT, "unsupported plan format");
        Ok(digest(&serde_json::to_vec(self)?))
    }

    pub(crate) fn check_recovery_state(&self, current: &State, next: &State) -> Result<()> {
        let before = &current.settings;
        let after = &next.settings;
        ensure!(
            self.image == before.id && self.base_revision == before.revision,
            "pending plan does not match the committed image revision"
        );
        self.check_publisher_generation(before)?;
        let revision = if self.config_update_revision.is_some() {
            before.revision
        } else {
            before.next_revision()?
        };
        ensure!(
            after.id == before.id
                && after.revision == revision
                && after.publisher_generation == before.publisher_generation
                && after.boot_parent == before.boot_parent
                && after.arch == before.arch
                && after.uid == before.uid
                && after.gid == before.gid
                && current.publishers.advanced_to(&next.publishers)
                && after.format == IMAGE_FORMAT,
            "pending state does not match the image identity or transaction revision"
        );
        ensure!(
            self.selected
                .iter()
                .map(|(name, hash)| (name, hash.as_str()))
                .eq(next
                    .installed
                    .iter()
                    .map(|(name, pkg)| (name, pkg.published.sha256.as_str()))),
            "pending package selection differs from the verified plan"
        );
        after.check_profile_intent(&next.installed)?;
        let (freezes, changes) = freeze::changes(current, &self.request)?;
        ensure!(
            after.freezes == freezes && self.freeze_changes == changes,
            "pending package freezes differ from the verified plan"
        );
        freeze::check(&after.freezes, &next.installed)?;
        let (mediators, policy) = self.request.requested_selection(before)?;
        ensure!(
            after.mediators == mediators,
            "pending mediator preferences differ from the verified plan"
        );
        ensure!(
            after.policy() == policy,
            "pending facet or variant policy differs from the verified plan"
        );
        Ok(())
    }

    pub(crate) fn publisher_generation(&self) -> u64 {
        self.publisher_generation
    }

    pub(crate) fn check_publisher_generation(&self, settings: &Settings) -> Result<()> {
        ensure!(
            self.publisher_generation == settings.publisher_generation,
            "publisher configuration changed after this plan was saved; generate a new plan"
        );
        Ok(())
    }

    /// How many vendor configuration files the plan stages for review.
    pub(crate) fn staged_config_updates(&self) -> usize {
        self.writes
            .iter()
            .filter(|write| is_config_update(&write.path) && write.replaces_file())
            .count()
    }

    pub(crate) fn config_payload(&self) -> Option<(String, &Node)> {
        let Request::ResolveConfig {
            path,
            take: ConfigChoice::Vendor,
        } = &self.request
        else {
            return None;
        };
        let revision = self.config_update_revision?;
        let write = self
            .writes
            .iter()
            .find(|write| write.path == *path && write.replaces_file())?;
        Some((config::vendor_copy(revision, path), write.after.as_ref()?))
    }
}

#[cfg(test)]
pub(crate) fn plan_default(path: &Path, request: Request) -> Result<Plan> {
    plan(path, request, PlanOptions::default())
}

#[cfg(test)]
pub(crate) fn plan_with_recommends(
    path: &Path,
    request: Request,
    install_recommends: bool,
) -> Result<Plan> {
    plan(
        path,
        request,
        PlanOptions {
            install_recommends,
            ..PlanOptions::default()
        },
    )
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct PlanOptions {
    pub install_recommends: bool,
    pub force_phased_update: bool,
}

impl Default for PlanOptions {
    fn default() -> Self {
        Self {
            install_recommends: true,
            force_phased_update: false,
        }
    }
}

pub(crate) fn plan(path: &Path, request: Request, options: PlanOptions) -> Result<Plan> {
    Ok(plan_image(path, request, options)?.0)
}

pub(crate) struct UpdateDiagnostics<'a> {
    pub held_back: &'a mut Vec<HeldBackUpdate>,
    pub explain: Option<&'a str>,
    pub advisories: Option<&'a mut Vec<ReleaseAdvisory>>,
}

#[cfg(test)]
pub(crate) fn inspect_update(
    path: &Path,
    diagnostics: UpdateDiagnostics<'_>,
    selection: UpdateSelection<'_>,
) -> Result<Plan> {
    inspect_update_with_state(path, diagnostics, selection).map(|(plan, _)| plan)
}

pub(crate) fn inspect_update_with_state(
    path: &Path,
    diagnostics: UpdateDiagnostics<'_>,
    selection: UpdateSelection<'_>,
) -> Result<(Plan, State)> {
    let UpdateDiagnostics {
        held_back,
        explain,
        mut advisories,
    } = diagnostics;
    held_back.clear();
    if let Some(advisories) = &mut advisories {
        advisories.clear();
    }
    if let Some(name) = explain {
        validate_name(name).context("invalid package name for --explain")?;
    }
    let image = Image::open_query(path)?;
    image.require_clean()?;
    let request = Request::Update;
    let (plan, next, _) = Planner::new(&image, &request, PlanOptions::default(), &selection).plan(
        image.state()?,
        request,
        Some(UpdateDiagnostics {
            held_back,
            explain,
            advisories,
        }),
    )?;
    held_back.retain_mut(|update| {
        let Some(package) = next.installed.get(&update.name) else {
            return false;
        };
        let selected = &package.published.manifest.version;
        update.selected = Some(selected.clone());
        selected.semantic() < update.available.semantic()
    });
    Ok((plan, next))
}

pub(crate) fn plan_image(
    path: &Path,
    request: Request,
    options: PlanOptions,
) -> Result<(Plan, State)> {
    let image = Image::open_query(path)?;
    image.require_clean()?;
    let state = image.state()?;
    let (plan, next, _) = Planner::new(&image, &request, options, &UpdateSelection::default())
        .plan(state, request, None)?;
    Ok((plan, next))
}

pub(crate) fn matching_advisories(path: &Path) -> Result<Vec<ReleaseAdvisory>> {
    let image = Image::open_query(path)?;
    image.require_clean()?;
    let state = image.state()?;
    let Some(profile) = image.select_profile(&state.publishers, &state.settings, None)? else {
        return Ok(Vec::new());
    };
    update::matching_advisories(&state, &profile.record)
}

#[derive(Clone, Copy, Default)]
pub(crate) struct UpdateSelection<'a> {
    pub git_updates: &'a [String],
    pub deferred_publishers: Option<&'a BTreeSet<String>>,
    /// Hold back changes that require staging for reboot.
    pub live_only: bool,
    /// Configured `stage-package` names when `live_only` is enabled.
    pub stage_packages: Option<&'a BTreeSet<String>>,
    /// Package name or `prefix/*` patterns excluded from updates and autoremove.
    pub exclude_packages: Option<&'a BTreeSet<String>>,
}

pub(crate) fn plan_system(
    path: &Path,
    request: Request,
    options: PlanOptions,
    selection: UpdateSelection<'_>,
) -> Result<(Plan, crate::systemd::LiveServices)> {
    let image = Image::open_query(path)?;
    image.require_clean()?;
    let before = image.state()?;
    let (plan, after, _) =
        Planner::new(&image, &request, options, &selection).plan(before.clone(), request, None)?;
    let services = crate::systemd::LiveServices::plan(&plan, &before, &after);
    Ok((plan, services))
}

fn resolve_local<'a, P: PackageInfo + 'a>(
    state: &'a State,
    available: Candidates<'_, impl IntoIterator<Item = &'a P>>,
    requested: &BTreeMap<&'a str, PackageSpec<'a>>,
    update: bool,
    exact: bool,
    install_recommends: bool,
) -> Result<(BTreeMap<String, Installed>, BTreeMap<String, Managed>)> {
    let mut pinned = requested.clone();
    for name in state.settings.profile_packages.keys() {
        let manifest = &state.installed[name].published.manifest;
        ensure!(
            requested
                .get(name.as_str())
                .is_none_or(|spec| spec.accepts(&manifest.version)),
            "{name} is protected by the installed signed profile; apply a signed profile update to change it"
        );
        ensure!(
            available
                .obsoletions
                .get(name)
                .is_none_or(|cutoff| manifest.version.semantic() > cutoff.semantic()),
            "the current catalog obsoletes protected package {name}; apply a signed profile update first"
        );
        pinned.insert(
            name.as_str(),
            PackageSpec {
                publisher: Some(&manifest.publisher),
                name,
                version: Some(manifest.version.clone()),
            },
        );
    }
    let (mut installed, paths) = resolve::resolve(
        &state.installed,
        available,
        &pinned,
        update,
        if exact {
            Retention::None
        } else {
            Retention::All
        },
        install_recommends,
        |installed| composition_paths(&state.settings, installed),
    )?;
    state.settings.check_profile_packages(&installed)?;
    for name in state.settings.profile_packages.keys() {
        installed
            .get_mut(name)
            .expect("checked profile package")
            .explicit = requested.contains_key(name.as_str()) || state.installed[name].explicit;
    }
    Ok((installed, paths))
}

/// Installed packages whose selected actions differ between two selections.
fn recomposed_packages(
    before: Selection<'_>,
    after: Selection<'_>,
    installed: &BTreeMap<String, Installed>,
) -> Result<BTreeSet<String>> {
    let before = resolve_facets(before, installed)?;
    let after = resolve_facets(after, installed)?;
    Ok(installed
        .iter()
        .filter(|(name, package)| {
            package
                .published
                .manifest
                .action
                .iter()
                .any(|action| before.applies(name, action) != after.applies(name, action))
        })
        .map(|(name, _)| name.clone())
        .collect())
}

/// Refuse per-package facet rules that reach packages protected by a signed release
/// profile, unless the profile allows overriding those facets.
fn check_profile_facets(
    image: &Image,
    state: &State,
    profile: Option<&ReleaseProfile>,
    installed: &BTreeMap<String, Installed>,
) -> Result<()> {
    if state.settings.package_facets.is_empty() || state.settings.profile_packages.is_empty() {
        return Ok(());
    }
    let archived;
    let profile = match profile {
        Some(profile) => profile,
        None => {
            archived = image.archived_profile(state)?;
            archived
                .as_ref()
                .context("missing archived release profile")?
        }
    };
    let facets = resolve_facets(state.settings.selection(), installed)?;
    for name in state.settings.profile_packages.keys() {
        for (facet, rule) in facets.overrides(name) {
            ensure!(
                profile
                    .facet_overrides
                    .iter()
                    .any(|allowed| facet_pattern_covers(allowed, &facet)),
                "facet rule {rule} reaches {name}, which the signed release profile protects; the profile does not allow overriding facet {facet}"
            );
        }
    }
    Ok(())
}

/// The publishers whose pinned trust root differs between the image's
/// state before planning and the planned state. A catalog checkpoint that
/// moves without the pin is not work on its own: every publication moves
/// it, and the next plan that changes the image records it.
fn trust_updates_between(publishers: &crate::image::Publishers, next: &State) -> BTreeSet<String> {
    publishers
        .as_slice()
        .iter()
        .zip(next.publishers.as_slice())
        .filter(|(before, after)| before.key != after.key)
        .map(|(_, after)| after.name.clone())
        .collect()
}

fn composition_paths(
    settings: &Settings,
    installed: &BTreeMap<String, Installed>,
) -> Result<BTreeMap<String, Managed>> {
    let paths = effective_paths(settings, installed)?;
    kernel::selected(installed, &paths)?;
    // Inside the resolver, a trigger output conflict rules out these
    // candidates as a file conflict does, instead of failing the plan.
    triggers::check_conflicts(installed, &paths)?;
    Ok(paths)
}

pub(crate) fn build(
    image: &Image,
    state: State,
    request: Request,
    saved: Option<&Plan>,
    install_recommends: bool,
) -> Result<(Plan, State, Vec<BuildReceipt>)> {
    let planner = Planner {
        image,
        saved,
        options: PlanOptions {
            install_recommends,
            force_phased_update: saved.is_some_and(|plan| plan.force_phased_update),
        },
        scope: UpgradeScope::of(saved, &UpdateSelection::default()),
    };
    let (mut plan, next, receipts) = planner.plan(state, request, None)?;
    // How a saved plan runs on the system is part of the plan.
    plan.system = saved.and_then(|saved| saved.system);
    Ok((plan, next, receipts))
}

/// What an upgrade selects beyond its request, from the saved plan when one
/// is being applied: tracked Git commits, deferred publishers, the live-only
/// filter, and excluded package patterns.
struct UpgradeScope<'a> {
    git_updates: &'a [String],
    deferred_publishers: &'a BTreeSet<String>,
    live_only: bool,
    stage_packages: &'a BTreeSet<String>,
    excluded_packages: &'a BTreeSet<String>,
}

impl<'a> UpgradeScope<'a> {
    fn of(saved: Option<&'a Plan>, selection: &UpdateSelection<'a>) -> Self {
        static NONE: BTreeSet<String> = BTreeSet::new();
        match saved {
            Some(plan) => Self {
                git_updates: &plan.git_updates,
                deferred_publishers: &plan.deferred_publishers,
                live_only: plan.live_only,
                stage_packages: &plan.live_only_stage_packages,
                excluded_packages: &plan.excluded_packages,
            },
            None => Self {
                git_updates: selection.git_updates,
                deferred_publishers: selection.deferred_publishers.unwrap_or(&NONE),
                live_only: selection.live_only,
                stage_packages: selection.stage_packages.unwrap_or(&NONE),
                excluded_packages: selection.exclude_packages.unwrap_or(&NONE),
            },
        }
    }

    fn is_excluded(&self, name: &str) -> bool {
        self.excluded_packages
            .iter()
            .any(|pattern| package_pattern_matches(pattern, name))
    }

    /// Refuse a scope that the request cannot have.
    fn check(&self, state: &State, request: &Request) -> Result<()> {
        let updating = matches!(request, Request::Update | Request::UpdateProfile);
        if !self.deferred_publishers.is_empty() {
            ensure!(updating, "deferring publishers requires an upgrade");
            let publishers = &state.publishers;
            let required = publishers.signed_publishers().len().max(1);
            for name in self.deferred_publishers {
                ensure!(
                    publishers.as_slice()[required..]
                        .iter()
                        .any(|publisher| &publisher.name == name),
                    "cannot defer required or unknown publisher {name}"
                );
            }
        }
        ensure!(
            self.git_updates.is_empty() || updating,
            "Git update selections require an upgrade"
        );
        ensure!(
            !self.live_only || updating,
            "--live-only requires an upgrade"
        );
        ensure!(
            !self.live_only || self.git_updates.is_empty(),
            "--live-only cannot include tracked Git updates"
        );
        ensure!(
            self.live_only || self.stage_packages.is_empty(),
            "live_only_stage_packages requires a live-only plan"
        );
        ensure!(
            self.excluded_packages.is_empty() || updating || matches!(request, Request::Autoremove),
            "excluded_packages requires an upgrade or autoremove"
        );
        for pattern in self.excluded_packages {
            validate_package_pattern(pattern)?;
        }
        Ok(())
    }

    /// The exact versions that tracked Git updates select, each from the
    /// tracking branch of an installed package's publisher.
    fn git_selected(&self, state: &State) -> Result<BTreeMap<&'a str, PackageSpec<'a>>> {
        if self.git_updates.is_empty() {
            return Ok(BTreeMap::new());
        }
        let selected = catalogs::requested(state, self.git_updates)?;
        for (name, target) in &selected {
            let package = state
                .installed
                .get(*name)
                .context("Git update package is not installed")?;
            let publisher = &package.published.manifest.publisher;
            ensure!(
                target.publisher == Some(publisher)
                    && target.version.is_some()
                    && state
                        .publishers
                        .get(publisher)
                        .and_then(|publisher| publisher.git.as_ref())
                        .and_then(crate::git_install::GitSource::branch)
                        .is_some(),
                "Git update must select an exact version from the installed tracking branch"
            );
        }
        Ok(selected)
    }
}

/// Check that the committed state is intact before a request reuses it:
/// its path ownership index matches the installed manifests, and its
/// archived catalogs verify. Returns the index.
fn check_committed(image: &Image, state: &State) -> Result<BTreeMap<String, Managed>> {
    let paths = crate::verify::manifest_paths(state)?;
    ensure!(
        paths == state.paths,
        "path ownership index differs from installed manifests"
    );
    image.verify_catalog_archives(state)?;
    Ok(paths)
}

/// A plan, the state it leads to, and the build receipts its packages need.
type Planned = (Plan, State, Vec<BuildReceipt>);

/// What planning any request shares: the image, the planning options, the
/// saved plan being applied, and what an upgrade selects beyond its request.
///
/// Planning runs in phases. [`Planner::plan`] checks the request, then
/// selects the packages and paths it leads to: from the installed packages
/// for requests that keep them, or from the publishers' catalogs in
/// [`Planner::select_from_catalogs`]. [`Planner::finalize`] then plans the writes,
/// configuration, triggers, and boot changes that reach that composition.
struct Planner<'a> {
    image: &'a Image,
    saved: Option<&'a Plan>,
    options: PlanOptions,
    scope: UpgradeScope<'a>,
}

/// The packages and paths a request selects, with what the plan records
/// about how they were chosen.
#[derive(Default)]
struct Composition<'c> {
    installed: BTreeMap<String, Installed>,
    paths: BTreeMap<String, Managed>,
    receipts: Vec<BuildReceipt>,
    /// The catalog each publisher's selection came from.
    catalogs: BTreeMap<String, String>,
    trust_updates: BTreeSet<String>,
    profile: Option<&'c ReleaseProfile>,
    /// The signed release the selection applies, when its identity changes.
    release: Option<ReleaseIdentity>,
    /// The facet and variant policy a recomposition moves to.
    next_policy: Option<crate::model::ImagePolicy>,
    recomposed: BTreeSet<String>,
}

impl Composition<'_> {
    fn of(installed: BTreeMap<String, Installed>, paths: BTreeMap<String, Managed>) -> Self {
        Self {
            installed,
            paths,
            ..Self::default()
        }
    }
}

impl<'a> Planner<'a> {
    fn new(
        image: &'a Image,
        request: &Request,
        options: PlanOptions,
        selection: &UpdateSelection<'a>,
    ) -> Self {
        Self {
            image,
            saved: None,
            options: PlanOptions {
                install_recommends: options.install_recommends && request.selects_packages(),
                ..options
            },
            scope: UpgradeScope::of(None, selection),
        }
    }

    fn plan(
        &self,
        mut state: State,
        request: Request,
        diagnostics: Option<UpdateDiagnostics<'_>>,
    ) -> Result<Planned> {
        let updating = matches!(request, Request::Update | Request::UpdateProfile);
        self.scope.check(&state, &request)?;
        ensure!(
            !self.options.force_phased_update || updating,
            "--force-rollout requires an update request"
        );
        ensure!(
            state.settings.bootstrap_catalog.is_none()
                || matches!(
                    request,
                    Request::InstallProfile | Request::InstallLock { .. }
                ),
            "install the pinned bootstrap release with cps install --profile first, or provision it with cps install --lock"
        );
        let release_profile = state.publishers.release_profile().is_some();
        let composition = match &request {
            Request::Mark { .. } => return self.mark(state, request),
            Request::Freeze { .. } | Request::Unfreeze { .. } => {
                return self.freeze(state, request);
            }
            Request::ChangeFacet { facets, .. } => {
                ensure!(!facets.is_empty(), "specify at least one facet change");
                ensure!(
                    !release_profile || facets.keys().all(|key| key.contains(':')),
                    "the signed release profile fixes this image's image-wide facets; change PACKAGE:FACET rules instead"
                );
                self.recompose(&state, &request)?
            }
            Request::ChangeVariant { variants } => {
                ensure!(!variants.is_empty(), "specify at least one variant change");
                ensure!(
                    !release_profile,
                    "the signed release profile fixes this image's variants"
                );
                self.recompose(&state, &request)?
            }
            Request::SetMediator { group, provider } => {
                validate_publisher(group).context("invalid mediator group")?;
                check_committed(self.image, &state)?;
                if let Some(provider) = provider {
                    validate_name(provider)?;
                    ensure!(
                        mediator_offers(
                            &resolve_facets(state.settings.selection(), &state.installed)?,
                            &state.installed
                        )
                        .get(group.as_str())
                        .is_some_and(|offers| offers.contains_key(provider.as_str())),
                        "{provider} is not an installed provider for mediator {group}"
                    );
                }
                state.settings.mediators = request.requested_selection(&state.settings)?.0;
                let paths = effective_paths(&state.settings, &state.installed)?;
                Composition::of(state.installed.clone(), paths)
            }
            Request::RunTriggers { triggers } => {
                ensure!(!triggers.is_empty(), "name at least one trigger to run");
                let paths = check_committed(self.image, &state)?;
                Composition::of(state.installed.clone(), paths)
            }
            Request::Repair { .. }
            | Request::RepairPaths { .. }
            | Request::Revert { .. }
            | Request::ResolveConfig { .. } => {
                let paths = check_committed(self.image, &state)?;
                Composition::of(state.installed.clone(), paths)
            }
            Request::Remove { packages } => remove(&state, packages)?,
            Request::Autoremove => self.autoremove(&state)?,
            Request::Install { .. }
            | Request::InstallBuildDeps { .. }
            | Request::ExactInstall { .. }
            | Request::InstallProfile
            | Request::InstallLock { .. }
            | Request::Update
            | Request::UpdateProfile => {
                return self.select_from_catalogs(state, request, diagnostics);
            }
        };
        self.finalize(state, request, composition)
    }

    /// Change which installed packages count as explicitly requested. No
    /// file changes.
    fn mark(&self, mut state: State, request: Request) -> Result<Planned> {
        let Request::Mark { choice, packages } = &request else {
            unreachable!("only mark requests change intent");
        };
        let (installed, intent_changes) = intent::mark(self.image, &mut state, *choice, packages)?;
        let mut plan = Plan::with_selection(
            &state.settings,
            request,
            self.options.install_recommends,
            &installed,
        );
        plan.intent_changes = intent_changes;
        state.settings.revision = state.settings.next_revision()?;
        state.installed = installed;
        Ok((plan, state, Vec::new()))
    }

    /// Freeze or unfreeze installed packages. No file changes.
    fn freeze(&self, mut state: State, request: Request) -> Result<Planned> {
        check_committed(self.image, &state)?;
        let (freezes, changes) = freeze::changes(&state, &request)?;
        let mut plan = Plan::with_selection(
            &state.settings,
            request,
            self.options.install_recommends,
            &state.installed,
        );
        plan.freeze_changes = changes;
        state.settings.freezes = freezes;
        state.settings.revision = state.settings.next_revision()?;
        Ok((plan, state, Vec::new()))
    }

    /// Keep the installed packages under a new facet or variant policy.
    fn recompose(&self, state: &State, request: &Request) -> Result<Composition<'static>> {
        let (_, policy) = request.requested_selection(&state.settings)?;
        check_committed(self.image, state)?;
        let paths = select_paths(
            policy.selection(&state.settings.arch),
            &state.settings.mediators,
            state.settings.ownership(),
            &state.installed,
        )?;
        let recomposed = recomposed_packages(
            state.settings.selection(),
            policy.selection(&state.settings.arch),
            &state.installed,
        )?;
        Ok(Composition {
            next_policy: Some(policy),
            recomposed,
            ..Composition::of(state.installed.clone(), paths)
        })
    }

    /// Keep what the explicitly installed (and any excluded) packages still need.
    fn autoremove(&self, state: &State) -> Result<Composition<'static>> {
        let requested = state
            .installed
            .iter()
            .filter(|(name, package)| package.explicit || self.scope.is_excluded(name))
            .map(|(name, package)| {
                let manifest = &package.published.manifest;
                (
                    name.as_str(),
                    PackageSpec {
                        publisher: Some(&manifest.publisher),
                        name,
                        version: Some(manifest.version.clone()),
                    },
                )
            })
            .collect();
        let (mut installed, paths) = resolve_local(
            state,
            Candidates {
                packages: std::iter::empty::<&Published>(),
                obsoletions: &BTreeMap::new(),
                freezes: &state.settings.freezes,
                profile_packages: &state.settings.profile_packages,
            },
            &requested,
            false,
            true,
            self.options.install_recommends,
        )?;
        // Retaining an excluded automatic dependency must not promote its mark.
        for (name, package) in &mut installed {
            package.explicit = state.installed.get(name).is_some_and(|old| old.explicit);
        }
        Ok(Composition::of(installed, paths))
    }

    /// Plan a request that selects packages from the publishers' catalogs:
    /// installs, provisioning a new image from a profile or lock, and
    /// upgrades. Loads the catalogs, resolves the composition, records the
    /// selection in the planned state, and finalizes the plan.
    fn select_from_catalogs(
        &self,
        mut state: State,
        request: Request,
        mut diagnostics: Option<UpdateDiagnostics<'_>>,
    ) -> Result<Planned> {
        let updating = matches!(request, Request::Update | Request::UpdateProfile);
        let git_selected = self.scope.git_selected(&state)?;
        let lock = match &request {
            Request::InstallLock { lock } => {
                lock.check_target(&state)?;
                Some(lock.as_ref())
            }
            _ => None,
        };
        let install_profile = matches!(request, Request::InstallProfile);
        if install_profile {
            ensure!(
                state.publishers.release_profile().is_some(),
                "install-profile requires a configured signed release profile"
            );
            ensure!(
                state.installed.is_empty(),
                "install-profile requires an image with no installed packages"
            );
        }

        // Build dependencies come from the recipes of the requested
        // packages, read from the same catalogs the install then uses.
        let build_dependencies;
        let (requested, build_pins) = match &request {
            Request::InstallBuildDeps { packages } => {
                let wanted = catalogs::requested(&state, packages)?;
                let selected = catalogs::load(self, &state, &wanted, false, None, None)?;
                build_dependencies = catalogs::build_dependencies(&state, &selected, &wanted)?;
                (
                    catalogs::requested(&state, &build_dependencies)?,
                    Some(selected.pins),
                )
            }
            Request::Install { packages } | Request::ExactInstall { packages } => {
                (catalogs::requested(&state, packages)?, None)
            }
            Request::InstallLock { lock } => (lock.selectors(), None),
            _ => (BTreeMap::new(), None),
        };
        let mut catalogs = catalogs::load(
            self,
            &state,
            &requested,
            updating,
            lock,
            diagnostics
                .as_mut()
                .and_then(|report| report.advisories.as_deref_mut()),
        )?;
        if let Some(pins) = build_pins {
            ensure!(
                pins == catalogs.pins,
                "publisher catalogs changed while resolving build dependencies; retry the install"
            );
        }
        retain_selected_git_builds(&state, &mut catalogs, &requested, &git_selected);

        let update_profile = matches!(request, Request::UpdateProfile)
            || matches!(request, Request::Update)
                && !state.installed.is_empty()
                && catalogs.profile.is_some();
        if let Some(diagnostics) = &mut diagnostics {
            // Keep the known candidates available even if resolution fails.
            *diagnostics.held_back = update::candidates(&state, &catalogs, update_profile);
        }
        if self.scope.live_only || !self.scope.excluded_packages.is_empty() {
            return self.plan_filtered_upgrade(state, &catalogs, update_profile, diagnostics);
        }

        let track_profile_intent = install_profile
            || update_profile
            || (!requested.is_empty() && !state.settings.profile_packages.is_empty());
        if track_profile_intent && state.settings.profile_intent.is_none() {
            state.settings.profile_intent = Some(Image::profile_intent(&state));
        }
        let applied_profile = if install_profile || update_profile {
            Some(
                catalogs
                    .profile
                    .as_ref()
                    .context("missing signed release profile")?,
            )
        } else {
            None
        };
        catalogs.renames.check_freezes(&state.settings.freezes)?;
        catalogs.renames.check_profile(
            |name| state.settings.profile_packages.contains_key(name),
            applied_profile.filter(|_| update_profile),
        )?;
        let mut successors = catalogs.renames.requirements();
        successors.extend(
            git_selected
                .iter()
                .map(|(&name, target)| (name, target.clone())),
        );
        let selector = Selector {
            candidates: &catalogs.candidates,
            profile: applied_profile.filter(|_| update_profile),
            retained: if track_profile_intent {
                retained_roots(&state, self.scope.deferred_publishers)
            } else {
                None
            },
            update: matches!(request, Request::Update),
            exact: matches!(request, Request::ExactInstall { .. }),
            install_recommends: self.options.install_recommends,
        };
        let (mut installed, paths) = if let Some(lock) = lock {
            replay_lock(&mut state, &catalogs, lock)?
        } else if let Some(profile) = applied_profile.filter(|_| install_profile) {
            let installed = catalogs.candidates.replay(profile)?;
            freeze::check(&state.settings.freezes, &installed)?;
            let paths = effective_paths(&state.settings, &installed)?;
            (installed, paths)
        } else {
            selector.select(&state, if updating { &successors } else { &requested })?
        };
        if let Some(diagnostics) = &mut diagnostics {
            selector.explain(
                self.image,
                &catalogs,
                &state,
                &successors,
                diagnostics,
                &installed,
            );
        }
        for name in git_selected.keys() {
            if let Some(package) = installed.get_mut(*name) {
                package.explicit = state.installed[*name].explicit;
            }
        }
        let (receipts, trust_updates) = self.adopt(
            &mut state,
            &catalogs,
            &catalogs.renames,
            applied_profile,
            &mut installed,
        )?;
        let release = applied_profile
            .or(lock.and(catalogs.profile.as_ref()))
            .map(|profile| record_release(&mut state, profile))
            .transpose()?
            .flatten();
        if lock.is_none()
            && let Some(intent) = &mut state.settings.profile_intent
        {
            if matches!(request, Request::ExactInstall { .. }) {
                intent.local.clear();
            }
            intent
                .local
                .extend(requested.keys().map(|name| (*name).to_owned()));
        }
        self.finalize(
            state,
            if update_profile {
                Request::UpdateProfile
            } else {
                request
            },
            Composition {
                receipts,
                catalogs: catalogs.pins.clone(),
                trust_updates,
                profile: catalogs.profile.as_ref(),
                release,
                ..Composition::of(installed, paths)
            },
        )
    }

    /// Record a selection from `catalogs` in the planned state: renamed
    /// packages keep their intent, an applied signed profile becomes the
    /// image's protected composition, and the publishers' pins advance.
    /// Returns the build receipts the selection needs and the publishers
    /// whose trust root changes.
    fn adopt(
        &self,
        state: &mut State,
        catalogs: &catalogs::Catalogs,
        renames: &Renames,
        profile: Option<&ReleaseProfile>,
        installed: &mut BTreeMap<String, Installed>,
    ) -> Result<(Vec<BuildReceipt>, BTreeSet<String>)> {
        if let Some(intent) = &mut state.settings.profile_intent {
            renames.transfer_local(&mut intent.local);
        } else if profile.is_none() {
            renames.transfer_explicit(&state.installed, installed);
        }
        let receipts = catalogs.verify_builds(self.image, state, installed)?;
        if let Some(profile) = profile {
            state
                .settings
                .profile_packages
                .clone_from(&profile.composition);
            if let Some(intent) = &mut state.settings.profile_intent {
                intent.roots = profile.roots.keys().cloned().collect();
            }
            state.settings.check_profile_packages(installed)?;
        }
        let previous = state.publishers.clone();
        state
            .settings
            .catalog_checkpoints
            .clone_from(&catalogs.checkpoints);
        state
            .publishers
            .advance_pins(&state.settings.catalog_checkpoints)?;
        Ok((receipts, trust_updates_between(&previous, state)))
    }
}

/// Record `profile`, read from the primary catalog the planned state
/// advanced to, as the release whose composition the image protects. An
/// unchanged identity keeps the publication that first carried it, so a wider
/// rollout alone is no work. Returns the release when its identity changes.
fn record_release(state: &mut State, profile: &ReleaseProfile) -> Result<Option<ReleaseIdentity>> {
    let primary = &state.publishers.as_slice()[0].name;
    let name = state
        .publishers
        .release_profile()
        .context("missing profile name")?;
    let checkpoint = state
        .settings
        .catalog_checkpoints
        .get(primary)
        .context("missing primary catalog checkpoint")?;
    let release = ReleaseIdentity::new(primary, name, checkpoint, profile)?;
    if state
        .settings
        .release
        .as_ref()
        .is_some_and(|applied| applied.identity == release.identity)
    {
        return Ok(None);
    }
    state.settings.release = Some(release.clone());
    Ok(Some(release))
}

/// Remove the named packages, keeping every other installed package.
fn remove(state: &State, packages: &[String]) -> Result<Composition<'static>> {
    let mut installed = state.installed.clone();
    for name in requested_names(packages)? {
        ensure!(
            installed.remove(&name).is_some(),
            "package is not installed: {name}"
        );
    }
    state.settings.check_profile_packages(&installed)?;
    resolve::check(&installed).context("removal would break installed dependencies")?;
    let paths = effective_paths(&state.settings, &installed)?;
    Ok(Composition::of(installed, paths))
}

/// Install exactly the packages of an image lock, with its mediators and,
/// when the lock carries one, its signed profile's protections.
fn replay_lock(
    state: &mut State,
    catalogs: &catalogs::Catalogs,
    lock: &ImageLock,
) -> Result<(BTreeMap<String, Installed>, BTreeMap<String, Managed>)> {
    let mut installed = lock.replay(&catalogs.candidates.packages)?;
    state.settings.mediators.clone_from(&lock.mediators);
    if let Some(profile) = &catalogs.profile {
        state
            .settings
            .profile_packages
            .clone_from(&profile.composition);
        state.settings.check_profile_packages(&installed)?;
        let roots: BTreeSet<_> = profile.roots.keys().cloned().collect();
        for name in &roots {
            installed
                .get_mut(name)
                .context("locked image omits a signed profile root")?
                .explicit = true;
        }
        state.settings.profile_intent = Some(ProfileIntent {
            roots,
            local: lock.local_roots.clone(),
        });
    }
    resolve::check(&installed).context("checking dependencies of the locked image")?;
    freeze::check(&state.settings.freezes, &installed)?;
    let paths = composition_paths(&state.settings, &installed)?;
    Ok((installed, paths))
}

/// Drop Git builds that this transaction did not select. A shared Git
/// catalog can contain approved builds from other boot roots; only a
/// transaction that selected an exact version can advance this root.
fn retain_selected_git_builds(
    state: &State,
    catalogs: &mut catalogs::Catalogs,
    requested: &BTreeMap<&str, PackageSpec<'_>>,
    git_selected: &BTreeMap<&str, PackageSpec<'_>>,
) {
    catalogs.candidates.packages.retain(|package| {
        let manifest = &package.manifest;
        if state
            .publishers
            .get(&manifest.publisher)
            .is_none_or(|publisher| publisher.git.is_none())
        {
            return true;
        }
        state
            .installed
            .get(&manifest.name)
            .is_some_and(|installed| installed.published.sha256 == package.sha256)
            || requested
                .get(manifest.name.as_str())
                .into_iter()
                .chain(git_selected.get(manifest.name.as_str()))
                .any(|target| {
                    target.publisher == Some(manifest.publisher.as_str())
                        && target.version.as_ref() == Some(&manifest.version)
                })
    });
}

/// The local roots that a signed profile update keeps: the packages the
/// image requested itself and those from deferred publishers.
fn retained_roots(
    state: &State,
    deferred_publishers: &BTreeSet<String>,
) -> Option<BTreeSet<String>> {
    let intent = state.settings.profile_intent.as_ref()?;
    let mut retained = intent.local.clone();
    retained.extend(
        state
            .installed
            .iter()
            .filter(|(_, package)| {
                deferred_publishers.contains(&package.published.manifest.publisher)
            })
            .map(|(name, _)| name.clone()),
    );
    Some(retained)
}

/// Selects packages from catalog candidates as an install or upgrade does:
/// by the signed profile it moves to, or by resolving the requirements.
struct Selector<'c, P> {
    candidates: &'c catalogs::CandidateSet<P>,
    /// The signed release profile an upgrade moves to.
    profile: Option<&'c ReleaseProfile>,
    /// The local roots a profile update keeps, when the image tracks them.
    retained: Option<BTreeSet<String>>,
    update: bool,
    exact: bool,
    install_recommends: bool,
}

impl<P: PackageInfo> Selector<'_, P> {
    fn select(
        &self,
        state: &State,
        requirements: &BTreeMap<&str, PackageSpec<'_>>,
    ) -> Result<(BTreeMap<String, Installed>, BTreeMap<String, Managed>)> {
        match self.profile {
            Some(profile) => self.candidates.update_profile(
                &state.installed,
                profile,
                crate::plan::ProfileUpdate {
                    freezes: &state.settings.freezes,
                    local_roots: self.retained.as_ref(),
                    renames: requirements,
                    install_recommends: self.install_recommends,
                },
                |installed| composition_paths(&state.settings, installed),
            ),
            None => resolve_local(
                state,
                Candidates {
                    packages: &self.candidates.packages,
                    obsoletions: &self.candidates.obsoletions,
                    freezes: &state.settings.freezes,
                    profile_packages: &state.settings.profile_packages,
                },
                requirements,
                self.update,
                self.exact,
                self.install_recommends,
            ),
        }
    }

    /// Explain why the package that `--explain` names stays behind: select
    /// again with its newest version required, and report what fails.
    fn explain(
        &self,
        image: &Image,
        catalogs: &catalogs::Catalogs,
        state: &State,
        requirements: &BTreeMap<&str, PackageSpec<'_>>,
        diagnostics: &mut UpdateDiagnostics<'_>,
        selected: &BTreeMap<String, Installed>,
    ) {
        let Some(name) = diagnostics.explain else {
            return;
        };
        let Some(candidate) = diagnostics
            .held_back
            .iter_mut()
            .find(|update| update.name == name)
        else {
            return;
        };
        if state.settings.freezes.contains_key(name)
            || candidate.live_only
            || selected.get(name).is_none_or(|package| {
                package.published.manifest.version.semantic() >= candidate.available.semantic()
            })
        {
            return;
        }
        let mut forced = requirements.clone();
        forced.insert(
            name,
            PackageSpec {
                publisher: Some(&candidate.publisher),
                name,
                version: Some(candidate.available.clone()),
            },
        );
        candidate.reason = match self
            .select(state, &forced)
            .and_then(|(installed, _)| catalogs.verify_builds(image, state, &installed))
        {
            Ok(_) => "The newer version fits when explicitly required; the automatic upgrade selected another combination".into(),
            Err(error) => format!("{error:#}"),
        };
    }
}

impl Planner<'_> {
    /// Plan the writes, configuration, triggers, and boot changes that move
    /// the committed state to `composition`, and the state they lead to.
    fn finalize(
        &self,
        mut state: State,
        request: Request,
        composition: Composition<'_>,
    ) -> Result<Planned> {
        let root = &self.image.root;
        let Composition {
            mut installed,
            paths,
            receipts,
            catalogs,
            trust_updates,
            profile,
            release,
            next_policy,
            recomposed,
        } = composition;
        if let Some(intent) = &mut state.settings.profile_intent {
            intent.local.retain(|name| installed.contains_key(name));
            for (name, package) in &mut installed {
                package.explicit = intent.roots.contains(name) || intent.local.contains(name);
            }
        }
        freeze::check(&state.settings.freezes, &installed)?;
        state.settings.check_state_paths(&paths)?;
        // Resolving a vendor proposal changes local configuration, so a staged
        // boot environment can still be activated at its original revision.
        let revision = if matches!(request, Request::ResolveConfig { .. }) {
            state.settings.revision
        } else {
            state.settings.next_revision()?
        };
        let kernel_install = kernel::transition(
            kernel::selected(&state.installed, &state.paths)?,
            kernel::selected(&installed, &paths)?,
        )?;
        let mut plan = Plan {
            force_phased_update: self.options.force_phased_update,
            git_updates: self.scope.git_updates.to_vec(),
            deferred_publishers: self.scope.deferred_publishers.clone(),
            live_only: self.scope.live_only,
            live_only_stage_packages: self.scope.stage_packages.clone(),
            excluded_packages: self.scope.excluded_packages.clone(),
            trust_updates,
            release,
            catalogs,
            systemd: systemd::plan_actions(&state, &installed, &paths),
            kernel_install,
            ..Plan::with_selection(
                &state.settings,
                request,
                self.options.install_recommends,
                &installed,
            )
        };
        plan.package_changes = package_changes(&state, &installed);

        triggers::check_conflicts(&installed, &paths)?;
        let mut writes = recovery_writes(root, &mut state, &paths, &mut plan)?;
        let moves = config::moves(&state, &installed, &paths)?;
        for (to, from) in &moves {
            config::plan_move(
                root,
                &mut state.settings,
                revision,
                (from, &state.paths[from].node),
                (to, &paths[to]),
                &mut writes,
            )?;
        }
        let reclaimed =
            config::reclaim_disabled(root, &mut state, revision, &installed, &paths, &mut writes)?;
        plan.preserved.extend(reclaimed.keys().cloned());
        let retired: BTreeSet<_> = moves
            .iter()
            .chain(&reclaimed)
            .filter(|(to, from)| to != from)
            .map(|(_, from)| from.as_str())
            .collect();
        // Outputs of the committed state's triggers. A package may take one
        // over: retiring its trigger then leaves the package's file in place.
        let generated = triggers::active_outputs(&state.installed, &state.paths);
        // Directories that this transaction replaces with a file or symlink.
        // Paths sort after their ancestors, so each is known before its contents.
        let mut replaced_directories = BTreeSet::new();
        for path in state
            .paths
            .keys()
            .chain(paths.keys())
            .collect::<BTreeSet<_>>()
        {
            if moves.contains_key(path)
                || reclaimed.contains_key(path)
                || retired.contains(path.as_str())
            {
                continue;
            }
            let before = state.paths.get(path);
            let after = paths.get(path);
            if before == after {
                continue;
            }
            let mut retired_update = None;
            if !after.is_some_and(|target| target.preserve)
                || before.map(|old| &old.node) != after.map(|new| &new.node)
            {
                retired_update = state.settings.config_updates.remove(path);
            }
            let observed = root.inspect(path)?;
            let mut local_config = false;
            let replaced = within(path, &replaced_directories);
            let destination = match after {
                Some(target) if target.node.is_dir() => match &observed {
                    None => Some(target.node.clone()),
                    Some(existing)
                        if !existing.is_dir() && before.is_some_and(|old| !old.node.is_dir()) =>
                    {
                        // A managed file or symlink becomes a directory. The new
                        // tree is assembled in staging and swapped into place.
                        ensure!(
                            !matches!(existing, Node::Special),
                            "path type conflict at {path}"
                        );
                        if let Some(old) = before
                            && old.preserve
                            && observed.as_ref() != Some(&old.node)
                        {
                            anyhow::bail!(
                                "replacing {path} with a directory would discard local config; \
                             move it aside or restore the vendor configuration with revert, then plan again"
                            );
                        }
                        Some(target.node.clone())
                    }
                    Some(existing) => {
                        if !target.implicit
                            && before.is_some_and(|old| !old.implicit && existing == &old.node)
                        {
                            // Update an explicitly owned directory only while its
                            // metadata still matches the installed declaration.
                            root.dir(path)?;
                            Some(target.node.clone())
                        } else {
                            check_directory(path, existing, target)?;
                            observed.clone()
                        }
                    }
                },
                Some(target)
                    if matches!(observed, Some(Node::Dir { .. }))
                        && before.is_some_and(|old| old.node.is_dir()) =>
                {
                    // A managed directory becomes a file or symlink. Its contents
                    // must all leave in this transaction; see check_replaced_directory.
                    replaced_directories.insert(path.as_str());
                    Some(target.node.clone())
                }
                Some(target) => {
                    ensure!(
                        !matches!(observed, Some(Node::Dir { .. } | Node::Special)),
                        "path type conflict at {path}"
                    );
                    ensure!(
                        before.is_some()
                            || observed.is_none()
                            || triggers::generated(&generated, path),
                        "unmanaged path already exists at {path}"
                    );
                    if let Some(old) = before
                        && old.preserve
                        && observed.as_ref() != Some(&old.node)
                    {
                        ensure!(
                            observed.as_ref().and_then(Node::capabilities).is_none(),
                            "unexpected file capabilities on preserved config {path}"
                        );
                        ensure!(
                            matches!(observed, None | Some(Node::File { .. })),
                            "config type changed at {path}"
                        );
                        ensure!(
                            target.preserve,
                            "replacement would discard local config {path}"
                        );
                        plan.preserved.push(path.clone());
                        if target.node != old.node {
                            stage_config(
                                root,
                                &mut state.settings,
                                revision,
                                path,
                                &target.node,
                                &mut writes,
                            )?;
                        }
                        if config::file_metadata(&old.node) != config::file_metadata(&target.node)
                            && let Some(after) = observed
                                .as_ref()
                                .and_then(|local| config::with_vendor_metadata(local, &target.node))
                        {
                            local_config = true;
                            Some(after)
                        } else {
                            observed.clone()
                        }
                    } else {
                        Some(target.node.clone())
                    }
                }
                None if before.is_some_and(|old| old.node.is_dir()) => {
                    if replaced
                        || state.settings.created_directories.contains(path)
                            && observed.as_ref() == before.map(|old| &old.node)
                    {
                        None
                    } else {
                        observed.clone()
                    }
                }
                None => {
                    ensure!(
                        !matches!(observed, Some(Node::Dir { .. } | Node::Special)),
                        "path type conflict at {path}"
                    );
                    if let Some(old) = before
                        && old.preserve
                        && observed.as_ref() != Some(&old.node)
                    {
                        ensure!(
                            observed.as_ref().and_then(Node::capabilities).is_none(),
                            "unexpected file capabilities on preserved config {path}"
                        );
                        plan.preserved.push(path.clone());
                        if next_policy.is_some() || observed.is_some() {
                            config::remember_unowned(
                                &state.installed,
                                &mut state.settings,
                                path,
                                old,
                                observed.clone(),
                                retired_update,
                                next_policy.is_none(),
                            )?;
                        }
                        observed.clone()
                    } else {
                        None
                    }
                }
            };
            if let (Some(old), Some(new)) = (before, after)
                && !old.owners.is_empty()
                && !new.owners.is_empty()
                && old.owners != new.owners
            {
                plan.transfers.push(Transfer {
                    path: path.clone(),
                    from: old.owners.clone(),
                    to: new.owners.clone(),
                });
            }
            let detach = before.is_some_and(|old| matches!(old.node, Node::Hardlink { .. }))
                && matches!(destination, Some(Node::File { .. }))
                && observed == destination;
            writes.insert(
                path.clone(),
                Write {
                    path: path.clone(),
                    before: observed,
                    after: destination,
                    detach,
                    local_config,
                    config_move: None,
                },
            );
        }
        for directory in &replaced_directories {
            check_replaced_directory(root, directory, &state, &writes, &generated)?;
        }
        let order = WriteOrder::new(
            (&state.installed, &state.paths),
            (&installed, &paths),
            &retired,
        );
        plan.writes = ordered_writes(root, &paths, writes, &order)?;
        plan_triggers(&mut plan, &state, &installed, &paths)?;
        state.settings.revision = revision;
        state.settings.bootstrap_catalog = None;
        if let Some(policy) = next_policy {
            state.settings.set_policy(policy);
        }
        plan.recomposed = recomposed;
        check_profile_facets(self.image, &state, profile, &installed)?;
        config::retain_disabled(&mut state.settings, &installed, &paths);

        record_created_directories(&mut state.settings, &plan.writes, &paths);
        state.installed = installed;
        state.paths = paths;
        Ok((plan, state, receipts))
    }
}

/// The package versions a plan changes, for its summary.
fn package_changes(before: &State, installed: &BTreeMap<String, Installed>) -> Vec<PackageChange> {
    let mut changes = Vec::new();
    for name in before
        .installed
        .keys()
        .chain(installed.keys())
        .collect::<BTreeSet<_>>()
    {
        let previous = before
            .installed
            .get(name)
            .map(|old| &old.published.manifest);
        let selected = installed.get(name).map(|new| &new.published.manifest);
        let from = previous.map(|manifest| manifest.version.to_string());
        let to = selected.map(|manifest| manifest.version.to_string());
        if from == to {
            continue;
        }
        let publisher = if before.publishers.as_slice().len() > 1 {
            selected
                .or(previous)
                .map(|manifest| manifest.publisher.clone())
        } else {
            None
        };
        changes.push(PackageChange {
            name: name.clone(),
            publisher,
            from,
            to,
            requires_reboot: previous
                .into_iter()
                .chain(selected)
                .any(|manifest| manifest.requires_reboot),
        });
    }
    changes
}

/// The writes a recovery request makes beyond moving to its composition:
/// restored package files, reverted configuration, or a resolved vendor
/// proposal.
fn recovery_writes(
    root: &Root,
    state: &mut State,
    paths: &BTreeMap<String, Managed>,
    plan: &mut Plan,
) -> Result<BTreeMap<String, Write>> {
    Ok(match &plan.request {
        Request::Repair { packages } => {
            repair::writes(root, state, packages, &[], &mut plan.preserved)?
        }
        Request::RepairPaths { paths } => {
            ensure!(!paths.is_empty(), "path repair requires at least one path");
            repair::writes(root, state, &[], paths, &mut plan.preserved)?
        }
        Request::Revert { paths: requested } => {
            ensure!(!requested.is_empty(), "revert requires at least one path");
            let selected = crate::verify::selected_paths(state, &[], requested)?
                .into_iter()
                .map(str::to_owned)
                .collect::<BTreeSet<_>>();
            repair::revert(root, &mut state.settings, paths, &selected)?
        }
        Request::ResolveConfig { path, take } => {
            let (revision, write) = config::resolve(root, &mut state.settings, paths, path, *take)?;
            plan.config_update_revision = Some(revision);
            BTreeMap::from([(path.clone(), write)])
        }
        Request::Install { .. }
        | Request::InstallBuildDeps { .. }
        | Request::ExactInstall { .. }
        | Request::InstallProfile
        | Request::InstallLock { .. }
        | Request::Mark { .. }
        | Request::Freeze { .. }
        | Request::Unfreeze { .. }
        | Request::Remove { .. }
        | Request::Autoremove
        | Request::ChangeFacet { .. }
        | Request::ChangeVariant { .. }
        | Request::SetMediator { .. }
        | Request::RunTriggers { .. }
        | Request::Update
        | Request::UpdateProfile => BTreeMap::new(),
    })
}

/// Plan the triggers that the writes set off, an initrd they regenerate,
/// and the payload bytes the writes fetch.
fn plan_triggers(
    plan: &mut Plan,
    before: &State,
    installed: &BTreeMap<String, Installed>,
    paths: &BTreeMap<String, Managed>,
) -> Result<()> {
    let requested = match &plan.request {
        Request::RunTriggers { triggers } => triggers.as_slice(),
        _ => &[],
    };
    let planned = triggers::plan(
        &before.installed,
        &before.paths,
        installed,
        paths,
        &plan.writes,
        requested,
    )?;
    plan.triggers = planned.run;
    plan.retired_triggers = planned.retire;
    if plan.kernel_install.is_none() {
        plan.kernel_install = regenerated_initrd(&plan.triggers, installed, paths)?;
    }
    plan.payload_bytes = payloads(&plan.writes)
        .values()
        .try_fold(0_u64, |total, node| {
            let Node::File { size, .. } = node else {
                unreachable!()
            };
            total
                .checked_add(*size)
                .context("payload byte count overflow")
        })?;
    Ok(())
}

/// Track the directories CPS created, so it removes them only while they
/// are still its own: keep those still managed as directories, and add
/// those the writes create.
fn record_created_directories(
    settings: &mut Settings,
    writes: &[Write],
    paths: &BTreeMap<String, Managed>,
) {
    settings
        .created_directories
        .retain(|path| paths.get(path).is_some_and(|managed| managed.node.is_dir()));
    settings.created_directories.extend(
        writes
            .iter()
            .filter(|write| {
                write.before.as_ref().is_none_or(|node| !node.is_dir())
                    && write.after.as_ref().is_some_and(Node::is_dir)
                    && paths.contains_key(&write.path)
            })
            .map(|write| write.path.clone()),
    );
}

#[derive(Default)]
struct UpgradeFilter {
    /// Whether a signed release profile transition is still allowed.
    allow_profile_update: bool,
    /// Installed packages pinned to their current version (neither upgraded nor removed).
    pinned_installed: BTreeSet<String>,
    /// Installed packages pinned specifically because an `exclude` pattern matched them.
    excluded_installed: BTreeSet<String>,
    /// Uninstalled packages excluded from selection in any version.
    blocked_packages: BTreeSet<String>,
    /// Specific candidate `(name, sha256)` pairs excluded because selecting them requires a reboot.
    blocked_candidates: BTreeSet<(String, String)>,
    /// Direct reboot reason recorded for each live-only-excluded package (for `--check` diagnostics).
    reasons: BTreeMap<String, String>,
    /// Reason the signed release profile update was held back, if any.
    profile_reason: Option<String>,
    /// Whether the profile holdback was solely due to `--live-only`.
    profile_held_by_live_only: bool,
}

struct BootCulprit {
    pin_installed: bool,
    reason: String,
}

fn profile_touches_excluded(
    current: &BTreeMap<String, String>,
    next: &BTreeMap<String, String>,
    is_excluded: impl Fn(&str) -> bool,
) -> bool {
    current
        .keys()
        .chain(next.keys())
        .any(|name| is_excluded(name) && current.get(name) != next.get(name))
}

impl Planner<'_> {
    /// Plan an upgrade with optional package exclusions and/or `--live-only`
    /// filtering. Exclusions pin matching installed packages and hold back
    /// signed release profiles atomically when a profile update touches an
    /// excluded package; `--live-only` additionally iterates until
    /// `Plan::boot_reason` is `None`.
    fn plan_filtered_upgrade(
        &self,
        state: State,
        catalogs: &catalogs::Catalogs,
        initial_update_profile: bool,
        mut diagnostics: Option<UpdateDiagnostics<'_>>,
    ) -> Result<Planned> {
        let stage_packages = self.scope.stage_packages;
        let mut filter = UpgradeFilter {
            allow_profile_update: initial_update_profile,
            ..UpgradeFilter::default()
        };
        if !self.scope.excluded_packages.is_empty() {
            for name in state.installed.keys() {
                if self.scope.is_excluded(name) {
                    filter.pinned_installed.insert(name.clone());
                    filter.excluded_installed.insert(name.clone());
                }
            }
            if filter.allow_profile_update
                && let Some(profile) = &catalogs.profile
                && profile_touches_excluded(
                    &state.settings.profile_packages,
                    &profile.composition,
                    |name| self.scope.is_excluded(name),
                )
            {
                filter.allow_profile_update = false;
                filter.profile_reason = Some(
                    "Signed release profile update changes an excluded package; held back atomically"
                        .into(),
                );
            }
        }
        let mut unconstrained_versions: Option<BTreeMap<String, crate::model::Version>> = None;

        loop {
            let mut attempt = state.clone();
            let update_profile = filter.allow_profile_update && catalogs.profile.is_some();
            if update_profile && attempt.settings.profile_intent.is_none() {
                attempt.settings.profile_intent = Some(Image::profile_intent(&attempt));
            }
            let profile = catalogs.profile.as_ref().filter(|_| update_profile);
            // Filter candidates according to the active exclusions and live-only pins.
            let filtered_packages: Vec<&crate::repo::Candidate> = catalogs
                .candidates
                .packages
                .iter()
                .filter(|candidate| {
                    let name = candidate.name();
                    if filter.blocked_packages.contains(name) {
                        return false;
                    }
                    if filter.pinned_installed.contains(name) {
                        return attempt
                            .installed
                            .get(name)
                            .is_some_and(|old| old.published.sha256 == candidate.sha256());
                    }
                    if !attempt.installed.contains_key(name) && self.scope.is_excluded(name) {
                        return false;
                    }
                    !filter
                        .blocked_candidates
                        .contains(&(name.to_owned(), candidate.sha256().to_owned()))
                })
                .collect();

            // Exempt pinned packages, protected profile packages (when the profile
            // update is held back), and installed packages whose non-obsolete
            // upgrades were all blocked so filtering never uninstalls them.
            let exempt_obsoletion = |name: &str| -> bool {
                if filter.pinned_installed.contains(name) {
                    return true;
                }
                if !update_profile && attempt.settings.profile_packages.contains_key(name) {
                    return true;
                }
                if attempt.installed.contains_key(name)
                    && filter
                        .blocked_candidates
                        .iter()
                        .any(|(blocked, _)| blocked == name)
                {
                    let cutoff = catalogs.candidates.obsoletions.get(name);
                    let has_newer = filtered_packages.iter().any(|candidate| {
                        candidate.name() == name
                            && cutoff.is_none_or(|c| candidate.version().semantic() > c.semantic())
                    });
                    if !has_newer {
                        return true;
                    }
                }
                false
            };
            let filtered_obsoletions: BTreeMap<String, crate::model::Version> = catalogs
                .candidates
                .obsoletions
                .iter()
                .filter(|(name, _)| !exempt_obsoletion(name))
                .map(|(name, cutoff)| (name.clone(), cutoff.clone()))
                .collect();
            let filtered_renames = catalogs.renames.filtered(|old, to| {
                !exempt_obsoletion(old)
                    && !filter.blocked_packages.contains(to)
                    && !self.scope.is_excluded(to)
                    && filtered_packages
                        .iter()
                        .any(|candidate| candidate.name() == to)
            });
            filtered_renames.check_freezes(&attempt.settings.freezes)?;
            filtered_renames.check_profile(
                |name| attempt.settings.profile_packages.contains_key(name),
                catalogs.profile.as_ref().filter(|_| update_profile),
            )?;

            let mut requirements = filtered_renames.requirements();
            for name in &filter.pinned_installed {
                if let Some(installed) = state.installed.get(name) {
                    let manifest = &installed.published.manifest;
                    requirements.insert(
                        name.as_str(),
                        PackageSpec {
                            publisher: Some(&manifest.publisher),
                            name: name.as_str(),
                            version: Some(manifest.version.clone()),
                        },
                    );
                }
            }

            let candidate_set = CandidateSet {
                packages: filtered_packages,
                obsoletions: filtered_obsoletions,
            };
            let selector = Selector {
                candidates: &candidate_set,
                profile,
                retained: if update_profile {
                    retained_roots(&attempt, self.scope.deferred_publishers)
                } else {
                    None
                },
                update: true,
                exact: false,
                install_recommends: self.options.install_recommends,
            };
            let profile_frozen = profile.is_some_and(|profile| {
                attempt.settings.freezes.keys().any(|name| {
                    profile.composition.get(name) != attempt.settings.profile_packages.get(name)
                })
            });
            let (mut installed, paths) = match selector.select(&attempt, &requirements) {
                Ok(selected) => selected,
                Err(error)
                    if update_profile
                        && !profile_frozen
                        && !self.scope.excluded_packages.is_empty() =>
                {
                    filter.allow_profile_update = false;
                    filter.profile_reason = Some(format!(
                        "Signed release profile update conflicts with excluded packages ({error:#}); held back atomically"
                    ));
                    continue;
                }
                Err(error) => return Err(error),
            };
            // Ephemeral pinning must not promote an automatic package to explicit.
            for name in &filter.pinned_installed {
                if let (Some(previous), Some(selected)) =
                    (state.installed.get(name), installed.get_mut(name))
                {
                    selected.explicit = previous.explicit;
                }
            }
            let (receipts, trust_updates) = self.adopt(
                &mut attempt,
                catalogs,
                &filtered_renames,
                profile,
                &mut installed,
            )?;
            let release = profile
                .map(|profile| record_release(&mut attempt, profile))
                .transpose()?
                .flatten();
            let (plan, next, receipts) = self.finalize(
                attempt,
                if update_profile {
                    Request::UpdateProfile
                } else {
                    Request::Update
                },
                Composition {
                    receipts,
                    catalogs: catalogs.pins.clone(),
                    trust_updates,
                    profile,
                    release,
                    ..Composition::of(installed, paths)
                },
            )?;

            if self.scope.live_only
                && let Some(reason) = plan.boot_reason(stage_packages)
            {
                if unconstrained_versions.is_none() {
                    unconstrained_versions = Some(
                        next.installed
                            .iter()
                            .map(|(name, pkg)| {
                                (name.clone(), pkg.published.manifest.version.clone())
                            })
                            .collect(),
                    );
                }
                filter.refine(
                    &state,
                    &next,
                    &plan,
                    catalogs.profile.as_ref().filter(|_| update_profile),
                    stage_packages,
                    &reason,
                )?;
                continue;
            }

            // Update `--check` diagnostics so held-back items explain exclusions
            // and `--live-only` deferrals cleanly.
            if let Some(diagnostics) = &mut diagnostics {
                let profile_packages_union = |name: &str| {
                    state.settings.profile_packages.contains_key(name)
                        || catalogs
                            .profile
                            .as_ref()
                            .is_some_and(|profile| profile.composition.contains_key(name))
                };
                for update in diagnostics.held_back.iter_mut() {
                    if state.settings.freezes.contains_key(&update.name) {
                        continue;
                    }
                    let final_version = next
                        .installed
                        .get(&update.name)
                        .map(|pkg| &pkg.published.manifest.version);
                    let held = final_version
                        .is_some_and(|version| version.semantic() < update.available.semantic());
                    if !held {
                        continue;
                    }
                    if filter.excluded_installed.contains(&update.name) {
                        update.reason = "Excluded by unattended-upgrade configuration".into();
                    } else if let Some(reason) = filter.reasons.get(&update.name) {
                        update.reason =
                            format!("Requires a reboot ({reason}); omitted by --live-only");
                        update.live_only = true;
                    } else if let Some(profile_reason) = &filter.profile_reason
                        && profile_packages_union(&update.name)
                    {
                        update.reason = profile_reason.clone();
                        update.live_only = filter.profile_held_by_live_only;
                    } else if let Some(unconstrained) = &unconstrained_versions
                        && unconstrained.get(&update.name).is_some_and(|v| {
                            final_version.is_some_and(|final_v| v.semantic() > final_v.semantic())
                        })
                    {
                        update.reason =
                            "Depends on an update that requires a reboot; omitted by --live-only"
                                .into();
                        update.live_only = true;
                    }
                }
                selector.explain(
                    self.image,
                    catalogs,
                    &state,
                    &requirements,
                    diagnostics,
                    &next.installed,
                );
            }
            return Ok((plan, next, receipts));
        }
    }
}

impl UpgradeFilter {
    /// Attribute every boot-staging trigger in `plan` back to the changed
    /// packages responsible for it, and tighten the filter for the next
    /// live-only iteration. `profile` is the signed profile the attempt
    /// moved to, if any.
    fn refine(
        &mut self,
        before: &State,
        after: &State,
        plan: &Plan,
        profile: Option<&ReleaseProfile>,
        stage_packages: &BTreeSet<String>,
        boot_reason: &str,
    ) -> Result<()> {
        let culprits = boot_culprits(before, after, plan, stage_packages)?;
        if let Some(profile) = profile
            && culprits.keys().any(|name| {
                profile.composition.contains_key(name)
                    || before.settings.profile_packages.contains_key(name)
            })
        {
            self.allow_profile_update = false;
            self.profile_reason = Some(format!(
                "Signed release profile update requires a reboot because {boot_reason}; omitted by --live-only"
            ));
            self.profile_held_by_live_only = true;
            return Ok(());
        }

        let mut progress = false;
        for (name, culprit) in culprits {
            self.reasons.entry(name.clone()).or_insert(culprit.reason);
            if culprit.pin_installed {
                if before.installed.contains_key(&name) {
                    progress |= self.pinned_installed.insert(name);
                } else {
                    progress |= self.blocked_packages.insert(name);
                }
            } else if let Some(selected) = after.installed.get(&name) {
                progress |= self
                    .blocked_candidates
                    .insert((name, selected.published.sha256.clone()));
            } else if before.installed.contains_key(&name) {
                progress |= self.pinned_installed.insert(name);
            }
        }
        ensure!(
            progress,
            "could not isolate a live-only upgrade from boot-sensitive change: {boot_reason}"
        );
        Ok(())
    }
}

/// Identify every changed package in `plan` that directly triggers a condition
/// checked by `Plan::boot_reason`.
fn boot_culprits(
    before: &State,
    after: &State,
    plan: &Plan,
    stage_packages: &BTreeSet<String>,
) -> Result<BTreeMap<String, BootCulprit>> {
    let changed: BTreeMap<&str, &PackageChange> = plan
        .package_changes
        .iter()
        .map(|change| (change.name.as_str(), change))
        .collect();
    let mut culprits = BTreeMap::<String, BootCulprit>::new();
    let mut record = |name: String, pin_installed: bool, reason: String| {
        culprits
            .entry(name)
            .and_modify(|existing| existing.pin_installed |= pin_installed)
            .or_insert(BootCulprit {
                pin_installed,
                reason,
            });
    };

    for change in &plan.package_changes {
        if change.requires_reboot {
            let pin = before
                .installed
                .get(&change.name)
                .is_some_and(|pkg| pkg.published.manifest.requires_reboot)
                || change.to.is_none();
            record(
                change.name.clone(),
                pin,
                format!("{} declares requires-reboot in its manifest", change.name),
            );
        }
        if stage_packages.contains(&change.name) {
            record(
                change.name.clone(),
                true,
                format!("{} is configured for staged changes", change.name),
            );
        }
    }

    if plan.kernel_install.is_some() {
        for (&name, change) in &changed {
            let old_kernel = before
                .installed
                .get(name)
                .and_then(|pkg| pkg.published.manifest.kernel.as_ref());
            let new_kernel = after
                .installed
                .get(name)
                .and_then(|pkg| pkg.published.manifest.kernel.as_ref());
            if old_kernel != new_kernel {
                let pin = old_kernel.is_some() || change.to.is_none();
                record(
                    name.to_owned(),
                    pin,
                    "changes the boot kernel or initramfs".into(),
                );
            }
        }
    }

    let initrd_path = plan
        .kernel_install
        .as_ref()
        .filter(|artifacts| artifacts.generated_initrd)
        .map(|artifacts| artifacts.kernel.initrd_path());
    let mut boot_runs = Vec::new();
    for run in &plan.triggers {
        let regens_initrd = match &initrd_path {
            Some(path) => run.find(&after.installed)?.generates(path),
            None => false,
        };
        if run.boot || regens_initrd {
            boot_runs.push(run);
        }
    }
    let boot_retired: Vec<&TriggerRun> = plan
        .retired_triggers
        .iter()
        .filter(|run| run.boot)
        .collect();
    if !boot_runs.is_empty() || !boot_retired.is_empty() {
        let causes = triggers::cause_packages(
            &before.installed,
            &before.paths,
            &after.installed,
            &after.paths,
            &plan.writes,
            &boot_runs,
            &boot_retired,
        );
        for pkg in causes {
            if changed.contains_key(pkg.as_str()) {
                let pin = !after.installed.contains_key(&pkg)
                    || boot_retired.iter().any(|run| run.package == pkg);
                record(pkg, pin, "triggers boot artifact generation".into());
            }
        }
    }

    for write in plan.writes.iter().filter(|write| write.boot_sensitive()) {
        for map in [&before.paths, &after.paths] {
            if let Some(managed) = map.get(&write.path) {
                for owner in &managed.owners {
                    if changed.contains_key(owner.as_str()) {
                        let pin = !after.installed.contains_key(owner);
                        record(
                            owner.clone(),
                            pin,
                            format!("changes boot-sensitive path {}", write.path),
                        );
                    }
                }
            }
        }
    }

    Ok(culprits)
}

/// The selected kernel of a composition, when planned triggers regenerate
/// its generated initramfs. The prepared boot artifacts must follow it.
fn regenerated_initrd(
    runs: &[TriggerRun],
    installed: &BTreeMap<String, Installed>,
    paths: &BTreeMap<String, Managed>,
) -> Result<Option<Artifacts>> {
    let Some(selected) = kernel::selected(installed, paths)? else {
        return Ok(None);
    };
    Ok((selected.generated_initrd
        && triggers::regenerates(runs, installed, &selected.kernel.initrd_path())?)
    .then_some(selected))
}

pub(crate) fn pending_repairs(root: &Root, state: &State) -> Result<Vec<Write>> {
    let paths = state.paths.keys().map(String::as_str);
    let writes = repair::write_paths(root, state, paths, &mut Vec::new())?;
    let current = (&state.installed, &state.paths);
    let retired = BTreeSet::new();
    ordered_writes(
        root,
        &state.paths,
        writes,
        &WriteOrder::new(current, current, &retired),
    )
}

/// Whether `path` lies beneath one of `directories`.
fn within(path: &str, directories: &BTreeSet<&str>) -> bool {
    path.match_indices('/')
        .any(|(index, _)| directories.contains(&path[..index]))
}

/// Refuse to replace a directory whose contents would not all leave with it.
///
/// Every entry beneath the directory must be a managed path that this
/// transaction removes, or a path that a committed trigger generated, which
/// leaves with the old tree. CPS never discards unmanaged files or locally
/// modified configuration, and it does not move them elsewhere either: the
/// administrator decides where they belong before the directory goes away.
fn check_replaced_directory(
    root: &Root,
    directory: &str,
    committed: &State,
    writes: &BTreeMap<String, Write>,
    generated: &[&str],
) -> Result<()> {
    const LISTED: usize = 20;
    let mut kept = Vec::new();
    root.walk_beneath(directory, |path, _| {
        if writes.get(path).is_some_and(|write| write.after.is_none()) {
            return Ok(true);
        }
        if !committed.paths.contains_key(path) && triggers::generated(generated, path) {
            return Ok(false);
        }
        kept.push(match committed.paths.get(path) {
            Some(managed) if managed.preserve => format!("{path} (locally modified configuration)"),
            Some(_) => format!("{path} (kept by this transaction)"),
            None if committed.settings.dormant_configs.contains_key(path) => {
                format!("{path} (retained local configuration)")
            }
            None => format!("{path} (not managed by CPS)"),
        });
        Ok(false)
    })
    .with_context(|| format!("checking the contents of {directory} before replacing it"))?;
    if kept.is_empty() {
        return Ok(());
    }
    let more = kept.len().saturating_sub(LISTED);
    kept.truncate(LISTED);
    let mut message = format!(
        "cannot replace directory {directory}: this transaction would not remove these paths beneath it:\n  {}",
        kept.join("\n  ")
    );
    if more > 0 {
        message.push_str(&format!("\n  and {more} more"));
    }
    message.push_str(
        "\nMove or remove them, or restore vendor configuration with revert, then plan again",
    );
    anyhow::bail!(message)
}

fn ordered_writes(
    root: &Root,
    paths: &BTreeMap<String, Managed>,
    mut writes: BTreeMap<String, Write>,
    order: &WriteOrder<'_>,
) -> Result<Vec<Write>> {
    // Replacing a regular file swaps its inode. Its aliases still refer to
    // the old inode even when their actions have not changed.
    for (path, managed) in paths {
        if let Node::Hardlink { target } = &managed.node
            && writes.get(target).is_some_and(Write::replaces_file)
            && !writes.contains_key(path)
        {
            let before = root.inspect(path)?;
            ensure!(
                !matches!(before, Some(Node::Dir { .. } | Node::Special)),
                "path type conflict at {path}"
            );
            writes.insert(
                path.clone(),
                Write {
                    path: path.clone(),
                    before,
                    after: Some(managed.node.clone()),
                    detach: false,
                    local_config: false,
                    config_move: None,
                },
            );
        }
    }
    for target in writes
        .values()
        .filter_map(Write::hardlink_target)
        .collect::<BTreeSet<_>>()
    {
        if !writes.get(target).is_some_and(Write::replaces_file) {
            let file = paths
                .get(target)
                .with_context(|| format!("missing hard link target {target}"))?;
            root.checked_hardlink_target(target, &file.node)?;
        }
    }
    let mut ordered: Vec<_> = writes.into_values().collect();
    order.sort(&mut ordered);
    Ok(ordered)
}

/// Paths whose changes take effect only after a reboot, so a transaction
/// that changes them must use a staged boot environment.
const BOOT_SENSITIVE: &[&str] = &[
    "boot",
    "efi",
    "usr/lib/modules",
    "usr/lib/firmware",
    "usr/lib/kernel",
    "usr/lib/systemd/boot",
    "usr/lib/systemd/systemd",
    "usr/bin/cps",
    "etc/cps",
    "etc/fstab",
    "etc/crypttab",
];
const BOOT_SENSITIVE_LOADERS: &[&str] = &["usr/lib/ld-linux", "lib64/ld-linux"];

/// Whether a trigger output pattern can generate a boot-sensitive path.
pub(crate) fn boot_sensitive_pattern(pattern: &str) -> bool {
    BOOT_SENSITIVE
        .iter()
        .any(|prefix| triggers::intersects(pattern, prefix))
        || BOOT_SENSITIVE_LOADERS
            .iter()
            .any(|prefix| triggers::intersects(pattern, &format!("{prefix}*")))
}

impl Plan {
    /// A plan that returns every path this plan journals to its state
    /// before the plan, for aborting it. Applied to the image in any mix of
    /// before and after states, it leaves the committed revision `base`.
    ///
    /// Each write runs backwards. Local configuration copied by a move or a
    /// metadata change is copied back from where the plan put it, aliases
    /// declared as hard links in `base` are linked again to their restored
    /// targets, and other files come from package payloads. Systemd actions
    /// and triggers are those of the change from `next` back to `base`, so
    /// generated outputs follow the restored files: triggers that `next`
    /// added are retired, and those it retired or whose inputs it changed
    /// run again.
    ///
    /// The prepared artifacts of a kernel live in a directory named after
    /// its packaged files, so preparing `base`'s own kernel again for a
    /// regenerated initramfs replaced them. The abort then prepares that
    /// kernel again, as it does whenever its triggers regenerate the
    /// initramfs of `base`'s kernel. A different kernel that the plan
    /// prepared left `base`'s artifacts untouched.
    pub(crate) fn inverse(&self, base: &State, next: &State) -> Result<Self> {
        let mut writes = BTreeMap::new();
        let mut retired = BTreeSet::new();
        for write in &self.writes {
            if write.before == write.after && !write.detach {
                continue;
            }
            let before = match &write.after {
                // A hard link reads as its target's inode.
                Some(Node::Hardlink { target }) => Some(
                    next.paths
                        .get(target)
                        .with_context(|| format!("missing hard link target {target}"))?
                        .node
                        .clone(),
                ),
                other => other.clone(),
            };
            let after = match base.paths.get(&write.path) {
                Some(
                    managed @ Managed {
                        node: Node::Hardlink { .. },
                        ..
                    },
                ) if write.before.is_some() => Some(managed.node.clone()),
                _ => write.before.clone(),
            };
            if let Some(migration) = &write.config_move
                && migration.from != write.path
            {
                retired.insert(write.path.as_str());
            }
            writes.insert(
                write.path.clone(),
                Write {
                    path: write.path.clone(),
                    before,
                    after,
                    detach: false,
                    local_config: write.local_config,
                    config_move: None,
                },
            );
        }
        // A moved configuration's local contents go back to their source.
        for write in &self.writes {
            if let Some(migration) = &write.config_move
                && migration.local.is_some()
                && migration.from != write.path
                && let Some(source) = writes.get_mut(&migration.from)
            {
                let local = write
                    .after
                    .clone()
                    .context("moved configuration has no destination contents")?;
                source.config_move = Some(ConfigMove {
                    from: write.path.clone(),
                    local: Some(local),
                });
            }
        }
        for (path, managed) in &base.paths {
            if let Node::Hardlink { target } = &managed.node {
                ensure!(
                    !writes.get(target).is_some_and(Write::replaces_file)
                        || writes.contains_key(path),
                    "aborting would leave {path} linked to the replaced {target}"
                );
            }
        }
        let mut writes: Vec<_> = writes.into_values().collect();
        WriteOrder::new(
            (&next.installed, &next.paths),
            (&base.installed, &base.paths),
            &retired,
        )
        .sort(&mut writes);
        let mut inverse = self.clone();
        inverse.writes = writes;
        inverse.systemd = systemd::plan_actions(next, &base.installed, &base.paths);
        let planned = triggers::plan(
            &next.installed,
            &next.paths,
            &base.installed,
            &base.paths,
            &inverse.writes,
            &[],
        )?;
        inverse.triggers = planned.run;
        inverse.retired_triggers = planned.retire;
        inverse.kernel_install = match kernel::selected(&base.installed, &base.paths)? {
            Some(selected) if self.kernel_install.as_ref() == Some(&selected) => Some(selected),
            _ => regenerated_initrd(&inverse.triggers, &base.installed, &base.paths)?,
        };
        inverse.transfers.clear();
        inverse.preserved.clear();
        for change in &mut inverse.package_changes {
            std::mem::swap(&mut change.from, &mut change.to);
        }
        Ok(inverse)
    }
}

impl Write {
    pub(crate) fn boot_sensitive(&self) -> bool {
        let path = Path::new(&self.path);
        (self.before != self.after || self.detach)
            && (BOOT_SENSITIVE.iter().any(|prefix| path.starts_with(prefix))
                || BOOT_SENSITIVE_LOADERS
                    .iter()
                    .any(|prefix| self.path.starts_with(prefix)))
    }

    pub(crate) fn beneath(&self, directory: &str) -> bool {
        self.path
            .strip_prefix(directory)
            .is_some_and(|rest| rest.starts_with('/'))
    }

    pub(crate) fn removes_directory(&self) -> bool {
        self.after.is_none() && self.before.as_ref().is_some_and(Node::is_dir)
    }

    pub(crate) fn replaces_file(&self) -> bool {
        matches!(self.after, Some(Node::File { .. })) && (self.before != self.after || self.detach)
    }

    pub(crate) fn needs_blob(&self) -> bool {
        self.replaces_file() && self.local_config_source().is_none()
    }

    pub(crate) fn local_config_source(&self) -> Option<(&str, &Node)> {
        if let Some(migration) = &self.config_move {
            return migration
                .local
                .as_ref()
                .map(|node| (migration.from.as_str(), node));
        }
        if self.local_config {
            return self.before.as_ref().map(|node| (self.path.as_str(), node));
        }
        None
    }

    pub(crate) fn hardlink_target(&self) -> Option<&str> {
        match &self.after {
            Some(Node::Hardlink { target }) => Some(target),
            _ => None,
        }
    }

    /// Whether this write replaces a directory with a file or symlink
    /// (`Some(false)`) or a file or symlink with a directory (`Some(true)`).
    ///
    /// Such a write also carries every write beneath its path: the new
    /// object, with any new directory tree, is assembled in staging and
    /// exchanged with the old one in a single rename.
    pub(crate) fn transition(&self) -> Option<bool> {
        match (&self.before, &self.after) {
            (Some(before), Some(after))
                if before.is_dir() != after.is_dir() && !matches!(before, Node::Special) =>
            {
                Some(after.is_dir())
            }
            _ => None,
        }
    }
}

fn requested_names(packages: &[String]) -> Result<BTreeSet<String>> {
    ensure!(!packages.is_empty(), "request requires a package name");
    for name in packages {
        validate_name(name)?;
    }
    Ok(packages.iter().cloned().collect())
}

pub(crate) fn config_update_prefix(revision: u64) -> String {
    format!("{CONFIG_UPDATES_DIRECTORY}/{revision}/")
}

fn stage_config(
    root: &Root,
    settings: &mut Settings,
    revision: u64,
    path: &str,
    node: &Node,
    writes: &mut BTreeMap<String, Write>,
) -> Result<()> {
    settings.config_updates.insert(path.to_owned(), revision);
    let path = config::vendor_copy(revision, path);
    let depth = STATE_DIRECTORY.split('/').count();
    for (index, _) in path.match_indices('/').skip(depth) {
        let parent = &path[..index];
        if !writes.contains_key(parent) {
            let before = root.inspect(parent)?;
            ensure!(
                before.as_ref().is_none_or(Node::is_dir),
                "config update directory conflict at {parent}"
            );
            let after = before.clone().unwrap_or_else(Node::implicit_directory);
            writes.insert(
                parent.to_owned(),
                Write {
                    path: parent.to_owned(),
                    before,
                    after: Some(after),
                    detach: false,
                    local_config: false,
                    config_move: None,
                },
            );
        }
    }
    ensure!(
        root.inspect(&path)?.is_none(),
        "config update already exists at {path}"
    );
    writes.insert(
        path.clone(),
        Write {
            path,
            before: None,
            after: Some(node.clone()),
            detach: false,
            local_config: false,
            config_move: None,
        },
    );
    Ok(())
}

pub(crate) fn payloads(writes: &[Write]) -> BTreeMap<&str, &Node> {
    writes
        .iter()
        .filter_map(|write| match &write.after {
            Some(node @ Node::File { sha256, .. }) if write.needs_blob() => {
                Some((sha256.as_str(), node))
            }
            _ => None,
        })
        .collect()
}
