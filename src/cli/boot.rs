use super::transaction::load_plan;
use super::{
    Exit,
    args::Image,
    output::{print_json, write_json_output},
};
use crate::system::{self, System};
use crate::{
    Activation, BootImage, Rollback, SbomFormat, capture_boot_environment, create_boot_image,
    create_image, destroy_btrfs_boot_environment, export_image_sbom, export_lock_sbom,
    list_boot_environments, mount_boot_environment, pinned_publisher, rename_boot_environment,
    rollback_btrfs_boot_environment, stage_btrfs_boot_environment, unmount_boot_environment,
};
use anyhow::{Context, Result, ensure};
use clap::{Args, Subcommand};
use std::{
    collections::BTreeMap,
    io::{self, Write},
    path::{Path, PathBuf},
};

#[derive(Subcommand)]
pub(super) enum ImageCommand {
    /// Initialize an empty directory as an image
    Create {
        /// Directory to initialize
        #[arg(long, value_name = "IMAGE")]
        root: PathBuf,
        /// Image configuration with publishers, architecture, facets, and variants
        #[arg(
            long,
            conflicts_with_all = ["repo", "trust_root", "arch", "facet", "variant"]
        )]
        config: Option<PathBuf>,
        /// Initialize with the publisher layout and bootstrap catalog of this lock
        #[arg(long, requires = "config")]
        lock: Option<PathBuf>,
        /// Initialize from a portable image bundle using locally configured trust
        #[arg(long, requires = "config", conflicts_with = "lock")]
        bundle: Option<PathBuf>,
        /// Bootstrap the configured release profile from this exact signed catalog
        #[arg(long, requires = "config", conflicts_with_all = ["lock", "bundle"])]
        bootstrap_catalog: Option<String>,
        /// Use this primary repository when bootstrapping a pinned release profile
        #[arg(long, requires = "bootstrap_catalog")]
        primary_repo: Option<PathBuf>,
        /// Local repository of the image's only publisher
        #[arg(long, required_unless_present = "config")]
        repo: Option<PathBuf>,
        /// Pinned trust root of the publisher, which also names it
        #[arg(long, required_unless_present = "config")]
        trust_root: Option<PathBuf>,
        /// Image architecture (default: the host's)
        #[arg(long)]
        arch: Option<String>,
        /// Set an image-wide facet rule (FACET, PREFIX.*, or *) or a per-package rule
        /// (PACKAGE:FACET, where PACKAGE may end in /*)
        #[arg(long, value_name = "[PACKAGE:]FACET=BOOL")]
        facet: Vec<String>,
        /// Apply the per-package --facet rules to each package's installed dependencies too
        #[arg(long, requires = "facet")]
        with_dependencies: bool,
        /// Set a variant other than arch, such as container=true
        #[arg(long, value_name = "NAME=VALUE")]
        variant: Vec<String>,
    },
    /// Hand an image that an unprivileged user built to root
    Adopt {
        /// Image to adopt, such as / on a system booted from a disk that a user built
        #[arg(long, value_name = "IMAGE")]
        root: PathBuf,
    },
    /// Compare committed package state between two roots, offline
    Diff {
        /// Include managed file actions and ownership
        #[arg(long)]
        paths: bool,
        #[arg(long)]
        json: bool,
        before: PathBuf,
        after: PathBuf,
    },
    /// Print a portable lock for an image's committed package composition
    Lock {
        #[command(flatten)]
        image: Image,
        /// Export the lock and its verified provisioning objects to a new directory
        #[arg(long)]
        export: Option<PathBuf>,
    },
    /// Export an SBOM (CycloneDX or SPDX JSON) for an installed image or image lock
    Sbom {
        /// Installed image root directory (conflicts with --lock)
        #[arg(long, conflicts_with = "lock")]
        root: Option<PathBuf>,
        /// Portable image lock JSON file (conflicts with --root)
        #[arg(long, conflicts_with = "root")]
        lock: Option<PathBuf>,
        /// Output SBOM format
        #[arg(long, value_enum, default_value_t = SbomFormat::CycloneDx)]
        format: SbomFormat,
        /// Include archived build attestation and catalog digests when available
        #[arg(long, conflicts_with = "lock")]
        include_provenance: bool,
        /// Write the JSON document to this file instead of stdout
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Write an inactive root and its known-good boot entry to a new copy of a GPT disk
    Disk {
        /// Directory that becomes the Btrfs top level. It holds only the declared root, environments, /var, and --subvol directories.
        #[arg(long)]
        btrfs_volume: PathBuf,
        /// Inactive CPS root in the volume directory, written as the root subvolume
        #[arg(long)]
        root: PathBuf,
        /// Empty directory in the volume directory, written as the environments subvolume
        #[arg(long)]
        environments: PathBuf,
        /// Empty directory in the volume directory, written as the shared /var subvolume that the root's /etc/fstab mounts
        #[arg(long)]
        var: Option<PathBuf>,
        /// Additional empty top-level subvolume and mount point as DIR:MOUNTPOINT (for example volume/@var-log:/var/log)
        #[arg(long = "subvol", value_name = "DIR:MOUNTPOINT")]
        subvolumes: Vec<crate::boot::ExtraSubvolume>,
        /// GPT disk with a systemd-boot ESP and the target Linux filesystem partition
        #[arg(long)]
        disk: PathBuf,
        /// GPT PARTUUID of the partition that receives the Btrfs filesystem
        #[arg(long)]
        root_partuuid: String,
        /// New disk file to write
        #[arg(short, long)]
        output: PathBuf,
        /// Kernel path in the root, for images without kernel-install artifacts
        #[arg(long, default_value = "boot/vmlinuz")]
        kernel: String,
        /// Initramfs path in the root, for images without kernel-install artifacts
        #[arg(long)]
        initrd: Option<String>,
        /// Kernel arguments that the installation requires
        #[arg(long, default_value = "")]
        options: String,
    },
}

/// Where boot environments live: explicit paths, or the running system's configuration.
#[derive(Args)]
pub(super) struct BootLocation {
    /// Distribution configuration that names the ESP and Btrfs volume
    #[arg(long, default_value = system::CONFIG)]
    config: PathBuf,
    /// Mount point of the EFI System Partition (default: from --config)
    #[arg(long)]
    esp: Option<PathBuf>,
    /// Mounted Btrfs top-level volume holding the roots (default: from --config)
    #[arg(long)]
    btrfs_volume: Option<PathBuf>,
}

impl BootLocation {
    /// The ESP and Btrfs volume, reading the configuration only for missing paths.
    fn resolve(self) -> Result<(PathBuf, PathBuf)> {
        if let (Some(esp), Some(volume)) = (&self.esp, &self.btrfs_volume) {
            return Ok((esp.clone(), volume.clone()));
        }
        let system = System::load(&self.config)?;
        let (esp, volume) = system.boot_paths();
        Ok((
            self.esp.unwrap_or_else(|| esp.to_owned()),
            self.btrfs_volume.unwrap_or_else(|| volume.to_owned()),
        ))
    }
}

/// Where the ESP is: an explicit path, or the running system's configuration.
#[derive(Args)]
pub(super) struct EspLocation {
    /// Distribution configuration that names the ESP
    #[arg(long, default_value = system::CONFIG)]
    config: PathBuf,
    /// Mount point of the EFI System Partition (default: from --config)
    #[arg(long)]
    esp: Option<PathBuf>,
}

impl EspLocation {
    /// The ESP, reading the configuration only when no path is given.
    fn resolve(self) -> Result<PathBuf> {
        match self.esp {
            Some(esp) => Ok(esp),
            None => Ok(System::load(&self.config)?.boot_paths().0.to_owned()),
        }
    }
}

#[derive(Subcommand)]
pub(super) enum BootCommand {
    /// List registered boot environments and the configured default
    List {
        #[command(flatten)]
        location: EspLocation,
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
    },
    /// Print the PCR 11 values each UKI environment reaches, for a TPM verifier
    Measurements {
        #[command(flatten)]
        location: EspLocation,
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
    },
    /// Snapshot the running system as a named environment without selecting it
    Create {
        #[arg(long, default_value = system::CONFIG)]
        config: PathBuf,
        /// Name for the new known-good environment
        name: String,
    },
    /// Name or rename a known-good environment without changing its boot ID
    Rename {
        #[command(flatten)]
        location: EspLocation,
        /// Environment name or ID
        environment: String,
        /// New name for the environment
        name: String,
    },
    /// Mount a registered environment read-only for inspection
    Mount {
        #[command(flatten)]
        location: BootLocation,
        /// Environment name or ID
        environment: String,
        /// Existing empty directory owned by root
        path: PathBuf,
    },
    /// Unmount an environment's inspection mount
    Unmount {
        #[command(flatten)]
        location: EspLocation,
        /// Environment name or ID
        environment: String,
        /// Path where the environment was mounted
        path: PathBuf,
    },
    /// Undo the last change by selecting the environment from before it for the next boot
    Rollback {
        #[command(flatten)]
        location: BootLocation,
        /// Show what would be selected and what it undoes without changing boot selection
        #[arg(short = 'n', long)]
        dry_run: bool,
        /// Include managed file actions and ownership in the preview. Requires --dry-run.
        #[arg(long, requires = "dry_run")]
        paths: bool,
        /// Print the preview as JSON. Requires --dry-run.
        #[arg(long, requires = "dry_run")]
        json: bool,
    },
    /// Stage a saved plan in a writable Btrfs snapshot of a read-only baseline
    Stage {
        #[arg(long)]
        source: PathBuf,
        /// New directory containing the staged root/ subvolume
        #[arg(short, long)]
        output: PathBuf,
        /// Start the staged root with an empty directory for this nested subvolume
        #[arg(long, value_name = "PATH")]
        exclude_subvolume: Vec<String>,
        plan: PathBuf,
    },
    /// Select a known-good environment for the next boot, or publish a boot entry for a root
    Activate {
        #[command(flatten)]
        location: BootLocation,
        /// Known-good environment name or ID to select
        #[arg(required_unless_present_any = ["root", "prepared"])]
        environment: Option<String>,
        /// Select the trial that `cps apply --no-select` prepared for this plan ID
        #[arg(
            long,
            value_name = "PLAN_ID",
            conflicts_with_all = ["environment", "root", "esp", "btrfs_volume"]
        )]
        prepared: Option<String>,
        /// Compare the configured default with the environment without changing boot selection
        #[arg(short = 'n', long, conflicts_with = "root")]
        dry_run: bool,
        /// Include managed file actions and ownership in the preview. Requires --dry-run.
        #[arg(long, requires = "dry_run")]
        paths: bool,
        /// Print the preview as JSON. Requires --dry-run.
        #[arg(long, requires = "dry_run")]
        json: bool,
        /// Publish a boot entry for this Btrfs root instead of selecting an existing entry
        #[arg(long, conflicts_with = "environment", requires_all = ["btrfs_volume", "esp"])]
        root: Option<PathBuf>,
        /// Use a direct GPT root partition instead of the mounted Btrfs filesystem UUID
        #[arg(long, requires = "root")]
        root_partuuid: Option<String>,
        #[arg(long, requires = "root", default_value = "boot/vmlinuz")]
        kernel: String,
        #[arg(long, requires = "root")]
        initrd: Option<String>,
        /// Build a snapshot-specific UKI and sign it with the host's sbctl key
        #[arg(long, requires = "root", conflicts_with = "uefi")]
        uki: bool,
        /// Sign a UKI and boot it directly from UEFI, with a one-shot trial
        #[arg(long, requires = "root")]
        uefi: bool,
        /// Extra kernel arguments; a signed UKI adds lockdown=integrity unless one is lockdown=MODE
        #[arg(long, requires = "root", default_value = "")]
        options: String,
        /// Trial attempts (default 2, or 1 with --uefi)
        #[arg(long, requires = "root")]
        tries: Option<u32>,
        #[arg(long, requires = "root")]
        known_good: bool,
        /// Tag the trial as auto-staged so subsequent live changes or newer upgrades may replace it
        #[arg(long, requires = "root", conflicts_with = "known_good")]
        auto_staged: bool,
        /// Sign a PCR 11 policy into the UKI with this PEM private key, kept outside boot environments
        #[arg(
            long,
            value_name = "PATH",
            requires = "root",
            requires = "pcr_public_key"
        )]
        pcr_private_key: Option<PathBuf>,
        /// PEM public key of --pcr-private-key, as enrolled in the TPM; each new UKI must embed it
        #[arg(
            long,
            value_name = "PATH",
            requires = "root",
            requires = "pcr_private_key"
        )]
        pcr_public_key: Option<PathBuf>,
    },
    /// Capture a running CPS Btrfs root as a directory with a read-only root/
    Capture {
        #[arg(long)]
        source: PathBuf,
        /// New path in a separate subvolume on the same Btrfs filesystem
        #[arg(short, long)]
        output: PathBuf,
        /// Capture an empty directory for this nested subvolume
        #[arg(long, value_name = "PATH")]
        exclude_subvolume: Vec<String>,
    },
    /// Retire an inactive root and its boot artifacts, or resume its cleanup
    Destroy {
        #[command(flatten)]
        location: BootLocation,
        /// Run every check without changing anything
        #[arg(short = 'n', long)]
        dry_run: bool,
        /// Environment name or ID to retire, as shown by boot list
        environment: String,
    },
    /// Remove old environments and failed trials under the boot-btrfs retention policy
    Prune {
        #[arg(long, default_value = system::CONFIG)]
        config: PathBuf,
        /// Unnamed known-good environments to keep, overriding keep-environments
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..=99))]
        keep: Option<u64>,
        /// Check and list the removals without changing anything
        #[arg(short = 'n', long)]
        dry_run: bool,
    },
    /// Cancel a pending or running trial and remove failed trials
    DiscardTrial {
        #[arg(long, default_value = system::CONFIG)]
        config: PathBuf,
        /// Only remove the unselected trial that `cps apply --no-select` prepared for this plan ID
        #[arg(long, value_name = "PLAN_ID")]
        prepared: Option<String>,
    },
    /// Merge the running /etc into the trial selected for the next boot.
    /// cps-finalize-trial.service runs this at shutdown.
    FinalizeTrial {
        #[arg(long, default_value = system::CONFIG)]
        config: PathBuf,
        /// Only request the merge at this boot's shutdown, for a trial staged
        /// during an earlier boot
        #[arg(long)]
        arm: bool,
        /// Run as cps-finalize-trial.service at shutdown, which also
        /// finalizes a requested kernel handover
        #[arg(long, hide = true, conflicts_with = "arm")]
        shutdown: bool,
    },
    /// Shut down and switch kernels into the pending staged trial
    Handover,
    /// Verify and promote the running UEFI or kernel handover trial
    Bless {
        #[arg(long, default_value = system::CONFIG)]
        config: PathBuf,
    },
}

fn print_etc_merge(trial: &str, report: &crate::EtcMergeReport) {
    if report.is_empty() {
        println!("No local /etc changes to merge into {trial}");
        return;
    }
    println!(
        "Merged /etc into {trial}: {} applied, {} merged, {} configuration updates, {} kept from \
         the update",
        report.applied.len(),
        report.merged.len(),
        report.config_updates.len(),
        report.conflicts.len()
    );
    for path in &report.config_updates {
        println!("  /{path}: kept the local edit; review the update with `cps config diff`");
    }
    for conflict in &report.conflicts {
        match &conflict.saved {
            Some(saved) => println!(
                "  /{}: kept the update's version, {}. The running version is saved at /{saved}",
                conflict.path, conflict.reason
            ),
            None => println!(
                "  /{}: kept the update's version, {}",
                conflict.path, conflict.reason
            ),
        }
    }
}

fn print_boot_prune(report: &system::BootPruneReport, dry_run: bool, report_empty: bool) -> Exit {
    for (id, kind) in &report.removed {
        let action = if dry_run { "Would remove" } else { "Removed" };
        println!("{action} {} {id}", system::removal_label(*kind));
    }
    for (id, error) in &report.failed {
        eprintln!("Could not remove {id}: {error}");
    }
    if report.removed.is_empty() && report.failed.is_empty() && report_empty {
        println!("Nothing to prune");
    }
    if report.failed.is_empty() {
        Exit::Ok
    } else {
        Exit::Error
    }
}

fn print_image_diff(diff: &crate::ImageDiff, json: bool) -> Result<()> {
    if json {
        return print_json(diff);
    }
    let describe = |entry: &crate::ImagePackage| {
        format!(
            "{}@{} [{}; local={}; profile={}]",
            entry.publisher,
            entry.version,
            entry.manifest_sha256,
            entry.requested,
            entry.profile_role
        )
    };
    let mut out = io::stdout().lock();
    writeln!(
        out,
        "{} revision {} → {} revision {}",
        diff.before.id, diff.before.revision, diff.after.id, diff.after.revision
    )?;
    if diff.before.architecture != diff.after.architecture {
        writeln!(
            out,
            "Architecture {} → {}",
            diff.before.architecture, diff.after.architecture
        )?;
    }
    if diff.before.profile != diff.after.profile {
        writeln!(
            out,
            "Profile {} → {}",
            diff.before.profile.as_deref().unwrap_or("—"),
            diff.after.profile.as_deref().unwrap_or("—")
        )?;
    }
    // Rules as `name=value` pairs, or `—` when there are none.
    fn rules<V: std::fmt::Display>(map: &BTreeMap<String, V>) -> String {
        if map.is_empty() {
            return "—".to_owned();
        }
        map.iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join(", ")
    }
    let package_rules = |map: &crate::model::PackageFacets| {
        let flat: BTreeMap<String, String> = map
            .iter()
            .flat_map(|(package, facets)| {
                facets.iter().map(move |(facet, rule)| {
                    let scope = if rule.with_dependencies { "+deps" } else { "" };
                    (format!("{package}:{facet}{scope}"), rule.value.to_string())
                })
            })
            .collect();
        rules(&flat)
    };
    let mut changed = |label: &str, before: String, after: String| -> io::Result<()> {
        if before != after {
            writeln!(out, "{label} {before} → {after}")?;
        }
        Ok(())
    };
    changed(
        "Facet rules",
        rules(&diff.before.facets),
        rules(&diff.after.facets),
    )?;
    changed(
        "Per-package facet rules",
        package_rules(&diff.before.package_facets),
        package_rules(&diff.after.package_facets),
    )?;
    changed(
        "Variants",
        rules(&diff.before.variants),
        rules(&diff.after.variants),
    )?;
    changed(
        "Mediator preferences",
        rules(&diff.before.mediators),
        rules(&diff.after.mediators),
    )?;
    if diff.packages.is_empty() {
        writeln!(out, "No package changes")?;
    }
    for change in &diff.packages {
        let before = change
            .before
            .as_ref()
            .map(describe)
            .unwrap_or_else(|| "—".into());
        let after = change
            .after
            .as_ref()
            .map(describe)
            .unwrap_or_else(|| "—".into());
        writeln!(out, "{}: {before} → {after}", change.name)?;
    }
    if let Some(paths) = &diff.paths {
        for change in paths {
            writeln!(
                out,
                "/{}: {} → {}",
                change.name,
                serde_json::to_string(&change.before)?,
                serde_json::to_string(&change.after)?
            )?;
        }
    }
    Ok(())
}

pub(super) fn run_image(command: ImageCommand) -> Result<Exit> {
    match command {
        ImageCommand::Diff {
            paths,
            json,
            before,
            after,
        } => {
            let diff = crate::image_diff(&before, &after, paths)?;
            print_image_diff(&diff, json)?;
            if !diff.packages.is_empty()
                || diff.paths.as_ref().is_some_and(|paths| !paths.is_empty())
            {
                return Ok(Exit::Found);
            }
        }
        ImageCommand::Adopt { root } => {
            let uid = crate::image::adopt_image(&root)?;
            println!("Adopted {} from UID {uid}", root.display());
        }
        ImageCommand::Lock { image, export } => {
            if let Some(output) = export {
                crate::export_image_bundle(&image.root, &output)?;
                println!("Exported image bundle to {}", output.display());
            } else {
                print_json(&crate::capture_image_lock(&image.root)?)?;
            }
        }
        ImageCommand::Create {
            root,
            config,
            lock,
            bundle,
            bootstrap_catalog,
            primary_repo,
            repo,
            trust_root,
            arch,
            facet,
            with_dependencies,
            variant,
        } => {
            let id = match (config, lock, bundle) {
                (Some(config), None, Some(bundle)) => {
                    crate::create_image_from_bundle(&root, &config, &bundle)?
                }
                (Some(config), Some(lock), None) => {
                    crate::create_image_from_lock(&root, &config, &crate::read_image_lock(&lock)?)?
                }
                (Some(path), None, None) => crate::create_configured_image_at(
                    &root,
                    &path,
                    bootstrap_catalog.as_deref(),
                    primary_repo.as_deref(),
                )?,
                (None, None, None) => {
                    let trust_root = trust_root.context("missing trust root")?;
                    create_image(
                        &root,
                        &repo.context("missing repository")?,
                        &pinned_publisher(&trust_root)?,
                        &trust_root,
                        arch.as_deref().unwrap_or(std::env::consts::ARCH),
                        parse_policy(facet, with_dependencies, variant)?,
                    )?
                }
                _ => anyhow::bail!("select either --lock or --bundle with --config"),
            };
            println!("Created image {id} at {}", root.display());
        }
        ImageCommand::Sbom {
            root,
            lock,
            format,
            include_provenance,
            output,
        } => {
            let document = match lock {
                Some(lock_path) => export_lock_sbom(&lock_path, format)?,
                None => export_image_sbom(
                    root.as_deref().unwrap_or(Path::new("/")),
                    format,
                    include_provenance,
                )?,
            };
            write_json_output(&document, output.as_deref())?;
        }
        ImageCommand::Disk {
            btrfs_volume,
            root,
            environments,
            var,
            subvolumes,
            disk,
            root_partuuid,
            output,
            kernel,
            initrd,
            options,
        } => {
            let id = create_boot_image(BootImage {
                volume: &btrfs_volume,
                root: &root,
                environments: &environments,
                var: var.as_deref(),
                subvolumes: &subvolumes,
                disk: &disk,
                root_partuuid: &root_partuuid,
                output: &output,
                kernel,
                initrd,
                options,
            })?;
            println!("Wrote {id} to {}", output.display());
        }
    }
    Ok(Exit::Ok)
}

/// Select a known-good environment, or without one the environment from
/// before the last change, for the next boot.
fn select_boot_environment(
    location: BootLocation,
    environment: Option<&str>,
    dry_run: bool,
    paths: bool,
    json: bool,
) -> Result<()> {
    let (esp, volume) = location.resolve()?;
    if dry_run {
        let (rollback, diff) = crate::preview_btrfs_rollback(&esp, &volume, environment, paths)?;
        if json {
            let mut preview = serde_json::json!({"target": rollback.id, "diff": diff});
            if environment.is_none() {
                preview["undone"] = rollback
                    .undone
                    .iter()
                    .map(|change| {
                        serde_json::json!({
                            "plan_id": change.plan_id,
                            "revision": change.revision,
                            "operation": change.operation,
                        })
                    })
                    .collect();
            }
            print_json(&preview)?;
        } else {
            println!("Would select {} for the next boot", rollback.id);
            print_undone(&rollback);
            print_image_diff(&diff, false)?;
        }
    } else {
        let rollback = rollback_btrfs_boot_environment(&esp, &volume, environment)?;
        println!("Selected {} for the next boot", rollback.id);
        print_undone(&rollback);
    }
    Ok(())
}

/// List the changes that a rollback undoes, newest first.
fn print_undone(rollback: &Rollback) {
    const SHOWN: usize = 10;
    if rollback.undone.is_empty() {
        return;
    }
    println!("This undoes:");
    for change in rollback.undone.iter().take(SHOWN) {
        let packages = change
            .details
            .as_ref()
            .map_or(0, |details| details.package_changes.len());
        let packages = match packages {
            0 => String::new(),
            1 => ", 1 package".to_owned(),
            count => format!(", {count} packages"),
        };
        println!(
            "  {} (revision {}{packages})",
            change.operation, change.revision
        );
    }
    if let Some(more @ 1..) = rollback.undone.len().checked_sub(SHOWN) {
        println!("  and {more} earlier; see `cps history`");
    }
}

/// Select the trial prepared for `plan_id`, or preview the selection.
fn select_prepared_trial(
    config: &Path,
    plan_id: &str,
    dry_run: bool,
    paths: bool,
    json: bool,
) -> Result<()> {
    let system = System::load(config)?;
    let held = system.lock()?;
    if dry_run {
        let (target, diff) = system.preview_prepared(&held, plan_id, paths)?;
        if json {
            print_json(&serde_json::json!({"target": target, "diff": diff}))?;
        } else {
            println!("Would select {target} for the next boot");
            print_image_diff(&diff, false)?;
        }
    } else {
        let id = system.select_prepared(&held, plan_id)?;
        println!("Selected {id} for the next boot. Reboot when ready to use the new system.");
    }
    Ok(())
}

pub(super) fn run_boot(command: BootCommand) -> Result<Exit> {
    match command {
        BootCommand::List { location, json } => {
            let esp = location.resolve()?;
            let environments = list_boot_environments(&esp)?;
            if json {
                print_json(&environments)?;
            } else if environments.is_empty() {
                writeln!(io::stdout().lock(), "No boot environments registered")?;
            } else {
                let by_filesystem = environments.iter().any(|entry| entry.root_uuid.is_some());
                let header = if by_filesystem {
                    "ROOT"
                } else {
                    "ROOT PARTUUID"
                };
                let mut out = io::stdout().lock();
                writeln!(out, "DEFAULT\tSTATUS\tID\t{header}\tTITLE\tNAME")?;
                let mut problems = Vec::new();
                for environment in environments {
                    let marker = if environment.is_default { "*" } else { "-" };
                    if let Some(error) = environment.invalid {
                        writeln!(
                            out,
                            "-\tinvalid\t{}\t-\t{}\t-",
                            environment.id, environment.title
                        )?;
                        problems.push(format!("{}: {error}", environment.title));
                        continue;
                    }
                    let status = if environment.is_retiring {
                        "retiring".to_owned()
                    } else {
                        match environment.tries_left {
                            None => "known-good".to_owned(),
                            Some(0) => "exhausted".to_owned(),
                            Some(tries) if environment.auto_staged => {
                                format!("auto-trial ({tries} left)")
                            }
                            Some(tries) => format!("trial ({tries} left)"),
                        }
                    };
                    let root = match environment.root_uuid {
                        Some(uuid) => format!("UUID={uuid}"),
                        None if by_filesystem => {
                            format!("PARTUUID={}", environment.root_partuuid)
                        }
                        None => environment.root_partuuid,
                    };
                    writeln!(
                        out,
                        "{marker}\t{status}\t{}\t{root}\t{}\t{}",
                        environment.id,
                        environment.title,
                        environment.name.as_deref().unwrap_or("-")
                    )?;
                }
                for problem in problems {
                    eprintln!("warning: unreadable boot entry {problem}");
                }
            }
        }
        BootCommand::Measurements { location, json } => {
            let esp = location.resolve()?;
            let environments = crate::boot::boot_measurements(&esp)?;
            // kexec keeps the PCRs of the boot that loaded the running kernel.
            let running_handover = std::fs::read_to_string("/proc/cmdline")
                .map_err(anyhow::Error::from)
                .and_then(|cmdline| Ok(crate::boot::handover_trial(&cmdline)?.is_some()))
                .context("reading the running kernel command line")?;
            if json {
                print_json(&serde_json::json!({
                    "running_handover": running_handover,
                    "environments": environments,
                }))?;
            } else {
                let mut out = io::stdout().lock();
                if running_handover {
                    writeln!(
                        out,
                        "The running kernel came from a staged handover; PCR 11 matches no environment"
                    )?;
                }
                writeln!(out, "ID\tSIGNED\tPHASE\tPCR 11")?;
                for environment in &environments {
                    let signed = if environment.pcr_signed { "yes" } else { "no" };
                    for value in &environment.pcr11 {
                        writeln!(
                            out,
                            "{}\t{signed}\t{}\t{}",
                            environment.id, value.phase, value.sha256
                        )?;
                    }
                }
            }
        }
        BootCommand::Create { config, name } => {
            let system = System::load(&config)?;
            let id = system.create_boot_environment(&system.lock()?, &name)?;
            println!("Created {name} ({id})");
        }
        BootCommand::Rename {
            location,
            environment,
            name,
        } => {
            let esp = location.resolve()?;
            let id = rename_boot_environment(&esp, &environment, &name)?;
            println!("Named {id} {name}");
        }
        BootCommand::Mount {
            location,
            environment,
            path,
        } => {
            let (esp, volume) = location.resolve()?;
            mount_boot_environment(&esp, &volume, &environment, &path)?;
            println!("Mounted {environment} read-only at {}", path.display());
        }
        BootCommand::Unmount {
            location,
            environment,
            path,
        } => {
            let esp = location.resolve()?;
            unmount_boot_environment(&esp, &environment, &path)?;
            println!("Unmounted {}", path.display());
        }
        BootCommand::Destroy {
            location,
            dry_run,
            environment,
        } => {
            let (esp, volume) = location.resolve()?;
            let id = destroy_btrfs_boot_environment(&esp, &volume, &environment, dry_run)?;
            println!(
                "{} {id}",
                if dry_run {
                    "Would destroy"
                } else {
                    "Destroyed"
                }
            );
        }
        BootCommand::Rollback {
            location,
            dry_run,
            paths,
            json,
        } => select_boot_environment(location, None, dry_run, paths, json)?,
        BootCommand::Activate {
            location,
            prepared: Some(plan_id),
            dry_run,
            paths,
            json,
            ..
        } => select_prepared_trial(&location.config, &plan_id, dry_run, paths, json)?,
        BootCommand::Activate {
            location,
            environment: Some(environment),
            dry_run,
            paths,
            json,
            ..
        } => select_boot_environment(location, Some(&environment), dry_run, paths, json)?,
        BootCommand::Activate {
            location,
            environment: None,
            root,
            root_partuuid,
            kernel,
            initrd,
            uki,
            uefi,
            options,
            tries,
            known_good,
            auto_staged,
            pcr_private_key,
            pcr_public_key,
            ..
        } => {
            let (esp, btrfs_volume) = location.resolve()?;
            let root = root.context("specify an environment or --root")?;
            let activation = Activation {
                root_partuuid,
                kernel,
                initrd,
                options,
                tries: tries.unwrap_or(if uefi { 1 } else { 2 }),
                known_good,
                auto_staged,
                pcr_key: pcr_private_key
                    .zip(pcr_public_key)
                    .map(|(private, public)| crate::boot::PcrKey { private, public }),
            };
            let id = if uefi {
                activation.activate_btrfs_uefi(&root, &btrfs_volume, &esp)?
            } else if uki {
                activation.activate_btrfs_uki(&root, &btrfs_volume, &esp)?
            } else {
                activation.activate_btrfs(&root, &btrfs_volume, &esp)?
            };
            if !known_good {
                system::arm_finalize();
            }
            println!("Activated {id}");
        }
        BootCommand::Handover => {
            let system = System::load(Path::new(system::CONFIG))?;
            let held = system.lock()?;
            system.handover(&held)?;
        }
        BootCommand::Bless { config } => {
            if let Some(id) = System::load(&config)?.bless()? {
                println!("Promoted {id} as the default boot environment");
            }
        }
        BootCommand::Prune {
            config,
            keep,
            dry_run,
        } => {
            let system = System::load(&config)?;
            let held = system.lock()?;
            let keep = keep.map(usize::try_from).transpose()?;
            let report = system.prune_boot_environments(&held, keep, dry_run)?;
            return Ok(print_boot_prune(&report, dry_run, true));
        }
        BootCommand::DiscardTrial {
            config,
            prepared: Some(plan_id),
        } => {
            let system = System::load(&config)?;
            let held = system.lock()?;
            match system.cancel_prepared(&held, &plan_id)? {
                Some(id) => println!("Cancelled prepared trial {id} for plan {plan_id}"),
                None => println!("No trial is prepared for plan {plan_id}"),
            }
        }
        BootCommand::DiscardTrial {
            config,
            prepared: None,
        } => {
            let system = System::load(&config)?;
            let held = system.lock()?;
            let discard = system.discard_trial(&held)?;
            match &discard.cancelled {
                Some(id) if discard.running => println!(
                    "Cancelled the running trial {id}. Reboot into its fallback; the next \
                     prune or staged change removes it."
                ),
                Some(id) => println!("Cancelled trial {id}"),
                None if discard.prune.removed.is_empty() && discard.prune.failed.is_empty() => {
                    println!("No pending or failed trial")
                }
                None => {}
            }
            return Ok(print_boot_prune(&discard.prune, false, false));
        }
        BootCommand::FinalizeTrial {
            config,
            arm,
            shutdown,
        } => {
            let system = System::load(&config)?;
            if arm {
                let _held = system.lock()?;
                match system.arm_finalize()? {
                    Some(id) => println!("The /etc merge into {id} runs at shutdown"),
                    None => println!("No trial is selected for the next boot"),
                }
                return Ok(Exit::Ok);
            }
            // Only the shutdown unit finalizes a requested handover: it loads
            // the kexec target, which must happen once, after services stop.
            let held = if shutdown {
                system.lock_for_finalize()?
            } else {
                system.lock()?
            };
            match system.finalize_trial(&held)? {
                system::Finalized::NoTrial => {
                    println!("No trial is selected for the next boot")
                }
                system::Finalized::NoBase { trial } => {
                    println!("Trial {trial} has no /etc merge base; its /etc stays as staged")
                }
                system::Finalized::Merged { trial, report } => print_etc_merge(&trial, &report),
            }
        }
        BootCommand::Capture {
            source,
            output,
            exclude_subvolume,
        } => {
            let id = capture_boot_environment(&source, &output, &exclude_subvolume)?;
            println!("Captured {id} at {}", output.display());
        }
        BootCommand::Stage {
            source,
            output,
            exclude_subvolume,
            plan,
        } => {
            let id = stage_btrfs_boot_environment(
                &source,
                &output,
                &load_plan(&plan)?,
                &exclude_subvolume,
            )?;
            println!("Staged {id} at {}", output.join("root").display());
        }
    }
    Ok(Exit::Ok)
}

fn parse_policy(
    facets: Vec<String>,
    with_dependencies: bool,
    variants: Vec<String>,
) -> Result<crate::ImagePolicy> {
    let mut policy = crate::ImagePolicy::default();
    for entry in facets {
        let (name, value) = entry
            .split_once('=')
            .context("expected --facet [PACKAGE:]FACET=BOOL")?;
        let value = value.parse().context("facet value must be true or false")?;
        policy.insert_facet(name, value, with_dependencies && name.contains(':'))?;
    }
    ensure!(
        !with_dependencies || !policy.package_facets.is_empty(),
        "--with-dependencies requires a --facet PACKAGE:FACET=BOOL rule"
    );
    for entry in variants {
        policy.insert_variant(&entry)?;
    }
    Ok(policy)
}
