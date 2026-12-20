use super::output::{print_json, print_lines, write_json_output};
use crate::model::Track;
use crate::{
    ReproducibilityState, archive_build_sources, export_rebuild_inputs, list_obsoletions,
    list_reproducibility, list_withdrawals, mark_non_reproducible, pinned_publisher,
    read_attestation, record_reproducible_rebuild, release, repository_publisher, verify_rebuild,
    withdraw_package,
};
use anyhow::{Context, Result};
use clap::{Args, Subcommand, ValueEnum};
use serde::Serialize;
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

mod client;
pub(super) use client::MirrorAuthArgs;
mod server;

const DEBUGINFOD_EXAMPLES: &str = "Examples:
  cps repo debuginfod --repo /srv/cps/canopa --trust-root canopa-trust.json \\
      -o /srv/cps-www/debuginfod

Run it after each publication: it writes only new files. Serve the directory
over HTTPS and point clients at it with DEBUGINFOD_URLS.";

const BRANCH_EXAMPLES: &str = "Examples:
  cps repo branch --repo /srv/cps/canopa-2027 --from /srv/cps/canopa \\
      --catalog \"$(cat /srv/cps/canopa/current)\" --track 2027 --key catalog.der

The new track starts with exactly the packages of the catalog, under the same
package IDs. Every later publication to the new repository continues the track.";

#[derive(Subcommand)]
pub(super) enum RepoCommand {
    #[command(flatten)]
    Server(server::ServerCommand),
    /// Create, rotate, sign, and inspect the publisher trust root
    Trust {
        #[command(subcommand)]
        command: TrustCommand,
    },
    /// Withdraw an exact published version from future package selections
    Withdraw {
        #[arg(long)]
        repo: PathBuf,
        /// Catalog key: PATH, file:PATH, or command:DESCRIPTOR (repeat to meet the catalog threshold)
        #[arg(long, value_name = "KEY", required = true)]
        key: Vec<PathBuf>,
        package_id: String,
    },
    /// List withdrawn package IDs and their original manifest digests
    Withdrawals {
        #[arg(long)]
        repo: PathBuf,
        /// Pinned trust root of the publisher, which also names it
        #[arg(long)]
        trust_root: PathBuf,
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
    },
    /// Replace old withdrawal records with signed tombstones up to a catalog sequence
    PruneWithdrawals {
        #[arg(long)]
        repo: PathBuf,
        /// Catalog key: PATH, file:PATH, or command:DESCRIPTOR (repeat to meet the catalog threshold)
        #[arg(long, value_name = "KEY", required = true)]
        key: Vec<PathBuf>,
        /// Exact current catalog to build on
        #[arg(long)]
        base: String,
        /// Prune records withdrawn at or before this catalog sequence
        #[arg(long, value_name = "SEQUENCE")]
        through: u64,
    },
    /// List signed package obsoletion cutoffs
    Obsoletions {
        #[arg(long)]
        repo: PathBuf,
        /// Pinned trust root of the publisher, which also names it
        #[arg(long)]
        trust_root: PathBuf,
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
    },
    /// Publish the exact current catalog again under the newest trust root
    Resign {
        #[arg(long)]
        repo: PathBuf,
        /// Catalog key: PATH, file:PATH, or command:DESCRIPTOR (repeat to meet the catalog threshold)
        #[arg(long, value_name = "KEY", required = true)]
        key: Vec<PathBuf>,
        /// Exact current catalog to build on
        #[arg(long)]
        base: String,
    },
    /// Start a release track in a new repository from a published catalog
    #[command(after_help = BRANCH_EXAMPLES)]
    Branch {
        /// The new repository; it may hold only a publish-policy.kdl
        #[arg(long)]
        repo: PathBuf,
        /// The repository whose catalog the track starts from
        #[arg(long)]
        from: PathBuf,
        /// The catalog of --from to start from
        #[arg(long, value_name = "SHA256")]
        catalog: String,
        /// Name of the new track
        #[arg(long)]
        track: Track,
        /// Catalog key: PATH, file:PATH, or command:DESCRIPTOR (repeat to meet the catalog threshold)
        #[arg(long, value_name = "KEY", required = true)]
        key: Vec<PathBuf>,
    },
    /// End the repository's track and name the track that replaces it
    EndOfLife {
        #[arg(long)]
        repo: PathBuf,
        /// Catalog key: PATH, file:PATH, or command:DESCRIPTOR (repeat to meet the catalog threshold)
        #[arg(long, value_name = "KEY", required = true)]
        key: Vec<PathBuf>,
        /// Exact current catalog to build on
        #[arg(long)]
        base: String,
        /// The track clients should move to
        #[arg(long)]
        successor: Track,
    },
    /// Widen one profile's rollout on the exact current catalog
    WidenRollout {
        #[arg(long)]
        repo: PathBuf,
        /// Catalog key: PATH, file:PATH, or command:DESCRIPTOR (repeat to meet the catalog threshold)
        #[arg(long, value_name = "KEY", required = true)]
        key: Vec<PathBuf>,
        /// Exact current catalog to build on
        #[arg(long)]
        base: String,
        #[arg(long)]
        profile: String,
        #[arg(long)]
        percentage: u8,
    },
    /// Enable a catalog-signed index for available package file lookups
    IndexFiles {
        #[arg(long)]
        repo: PathBuf,
        /// Catalog key: PATH, file:PATH, or command:DESCRIPTOR (repeat to meet the catalog threshold)
        #[arg(long, value_name = "KEY", required = true)]
        key: Vec<PathBuf>,
    },
    /// Attach verified source files to a published build
    ArchiveSources {
        #[arg(long)]
        repo: PathBuf,
        /// Catalog key: PATH, file:PATH, or command:DESCRIPTOR (repeat to meet the catalog threshold)
        #[arg(long, value_name = "KEY", required = true)]
        key: Vec<PathBuf>,
        #[arg(long)]
        source_cache: PathBuf,
        package_id: String,
    },
    /// Print the signed build evidence for a full package ID
    Attestation {
        #[arg(long)]
        repo: PathBuf,
        /// Pinned trust root of the publisher, which also names it
        #[arg(long)]
        trust_root: PathBuf,
        package_id: String,
    },
    /// Extract the recipe, reviewed manifest, and attestation for an exact package
    RebuildInputs {
        #[arg(long)]
        repo: PathBuf,
        /// Pinned trust root of the publisher, which also names it
        #[arg(long)]
        trust_root: PathBuf,
        /// Select a historical signed catalog by SHA-256
        #[arg(long)]
        catalog: Option<String>,
        /// New directory for the authenticated inputs
        #[arg(short, long)]
        output: PathBuf,
        package_id: String,
    },
    /// Compare a local build bundle with the attestation admitted by a signed catalog
    VerifyRebuild {
        #[arg(long)]
        repo: PathBuf,
        /// Pinned trust root of the publisher, which also names it
        #[arg(long)]
        trust_root: PathBuf,
        /// Select a historical signed catalog by SHA-256
        #[arg(long)]
        catalog: Option<String>,
        #[arg(long)]
        bundle: PathBuf,
        /// Verify the bundle's matching statement under a separate builder key
        #[arg(long)]
        witness_key: Option<PathBuf>,
        package_id: String,
    },
    /// Inspect and update the repository's package reproducibility registry
    Reproducibility {
        #[command(subcommand)]
        command: ReproducibilityCommand,
    },
    /// Export a CycloneDX or SPDX JSON SBOM for a verified catalog or signed release profile
    Sbom {
        #[arg(long)]
        repo: PathBuf,
        /// Pinned trust root of the publisher, which also names it
        #[arg(long)]
        trust_root: PathBuf,
        /// Scope the SBOM to one signed release profile composition
        #[arg(long)]
        profile: Option<String>,
        /// Select a historical signed catalog by SHA-256
        #[arg(long, value_name = "SHA256")]
        catalog: Option<String>,
        /// Companion repository and trust root for profiles with companion publishers (REPO:TRUST_ROOT)
        #[arg(long = "companion", value_name = "REPO:TRUST_ROOT")]
        companions: Vec<crate::CompanionRepo>,
        /// Output SBOM format
        #[arg(long, value_enum, default_value_t = crate::SbomFormat::CycloneDx)]
        format: crate::SbomFormat,
        /// Include build attestation and catalog digests when available
        #[arg(long)]
        include_provenance: bool,
        /// Write the JSON document to this file instead of stdout
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Export signed release profile advisories as a CSAF 2.0 VEX JSON document
    Csaf {
        #[arg(long)]
        repo: PathBuf,
        /// Pinned trust root of the publisher, which also names it
        #[arg(long)]
        trust_root: PathBuf,
        /// Signed release profile name
        #[arg(long)]
        profile: String,
        /// Select a historical signed catalog by SHA-256
        #[arg(long, value_name = "SHA256")]
        catalog: Option<String>,
        /// Companion repository and trust root for profiles with companion publishers (REPO:TRUST_ROOT)
        #[arg(long = "companion", value_name = "REPO:TRUST_ROOT")]
        companions: Vec<crate::CompanionRepo>,
        /// Write the JSON document to this file instead of stdout
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Write a static debuginfod tree of the ELF files in the current catalog
    #[command(after_help = DEBUGINFOD_EXAMPLES)]
    Debuginfod {
        #[arg(long)]
        repo: PathBuf,
        /// Pinned trust root of the publisher, which also names it
        #[arg(long)]
        trust_root: PathBuf,
        /// Directory to create or update, served as the debuginfod URL
        #[arg(short, long)]
        output: PathBuf,
    },
    /// Check that every object a signed catalog reaches is present and intact
    Verify {
        #[arg(long)]
        repo: PathBuf,
        /// Pinned trust root of the publisher, which also names it
        #[arg(long)]
        trust_root: PathBuf,
        /// Check this signed catalog instead of the current one
        #[arg(long, value_name = "SHA256")]
        catalog: Option<String>,
    },
    /// Remove unreachable objects from a publisher repository
    Gc {
        #[arg(long)]
        repo: PathBuf,
        /// Pinned trust root of the publisher, which also names it
        #[arg(long)]
        trust_root: PathBuf,
        /// Also retain objects reached by this historical catalog
        #[arg(long = "keep-catalog", value_name = "SHA256")]
        keep_catalogs: Vec<String>,
        /// Report what would be removed without deleting files
        #[arg(short = 'n', long)]
        dry_run: bool,
    },
    #[command(flatten)]
    Export(server::ExportCommand),
    #[command(flatten)]
    Client(client::ClientCommand),
}

pub(super) fn run(command: RepoCommand) -> Result<()> {
    match command {
        RepoCommand::Server(command) => return server::run(command),
        RepoCommand::Trust { command } => run_trust(command)?,
        RepoCommand::WidenRollout {
            repo,
            key,
            base,
            profile,
            percentage,
        } => {
            let publisher = repository_publisher(&repo)?;
            let hash = crate::widen_rollout(&repo, &publisher, &key, &base, &profile, percentage)?;
            println!("Published catalog {hash}");
        }
        RepoCommand::PruneWithdrawals {
            repo,
            key,
            base,
            through,
        } => {
            let publisher = repository_publisher(&repo)?;
            let (hash, pruned) = crate::prune_withdrawals(&repo, &publisher, &key, &base, through)?;
            println!("Pruned {pruned} withdrawals; catalog {hash}");
        }
        RepoCommand::IndexFiles { repo, key } => {
            let publisher = repository_publisher(&repo)?;
            println!(
                "Catalog {}",
                crate::enable_file_index(&repo, &publisher, &key)?
            );
        }
        RepoCommand::Branch {
            repo,
            from,
            catalog,
            track,
            key,
        } => {
            println!(
                "Published catalog {} of track {track}",
                crate::branch_catalog(&from, &repo, &key, &catalog, &track)?
            );
        }
        RepoCommand::EndOfLife {
            repo,
            key,
            base,
            successor,
        } => {
            let publisher = repository_publisher(&repo)?;
            println!(
                "Published catalog {}",
                crate::end_track(&repo, &publisher, &key, &base, &successor)?
            );
        }
        RepoCommand::Resign { repo, key, base } => {
            let publisher = repository_publisher(&repo)?;
            println!(
                "Published catalog {}",
                crate::resign_catalog(&repo, &publisher, &key, &base)?
            );
        }
        RepoCommand::Obsoletions {
            repo,
            trust_root,
            json,
        } => {
            let ids = list_obsoletions(&repo, &pinned_publisher(&trust_root)?, &trust_root)?;
            print_lines(ids.into_iter().collect(), json)?;
        }
        RepoCommand::Attestation {
            repo,
            trust_root,
            package_id,
        } => {
            let bytes = read_attestation(
                &repo,
                &pinned_publisher(&trust_root)?,
                &trust_root,
                &package_id,
            )?;
            let mut stdout = std::io::stdout().lock();
            stdout.write_all(&bytes)?;
            writeln!(stdout)?;
        }
        RepoCommand::RebuildInputs {
            repo,
            trust_root,
            catalog,
            output,
            package_id,
        } => {
            let recipe = export_rebuild_inputs(
                &repo,
                &pinned_publisher(&trust_root)?,
                &trust_root,
                &package_id,
                catalog.as_deref(),
                &output,
            )?;
            println!("{}", recipe.display());
        }
        RepoCommand::VerifyRebuild {
            repo,
            trust_root,
            catalog,
            bundle,
            witness_key,
            package_id,
        } => {
            let count = verify_rebuild(
                &repo,
                &pinned_publisher(&trust_root)?,
                &trust_root,
                &package_id,
                catalog.as_deref(),
                &bundle,
                witness_key.as_deref(),
            )?;
            println!("Verified {count} rebuilt payload(s) for {package_id}");
            if witness_key.is_some() {
                println!("Verified a matching statement from a separate rebuild signer");
            }
        }
        RepoCommand::Reproducibility { command } => match command {
            ReproducibilityCommand::List {
                repo,
                trust_root,
                status,
                json,
            } => {
                let entries = list_reproducibility(
                    &repo,
                    &pinned_publisher(&trust_root)?,
                    &trust_root,
                    status.map(Into::into),
                )?;
                if json {
                    print_json(&entries)?;
                } else {
                    for entry in entries {
                        let mut line = format!("{}\t{}", entry.status.as_str(), entry.package);
                        if let Some(reason) = entry.reason {
                            line.push('\t');
                            line.push_str(&reason);
                        } else if let Some(witness) = entry.witness_key {
                            line.push_str("\twitness=");
                            line.push_str(&witness);
                        }
                        println!("{line}");
                    }
                }
            }
            ReproducibilityCommand::Verify {
                repo,
                key,
                bundle,
                witness_key,
                package_id,
            } => {
                let (catalog, count, packages) = record_reproducible_rebuild(
                    &repo,
                    &key,
                    &package_id,
                    &bundle,
                    witness_key.as_deref(),
                )?;
                println!(
                    "Verified {count} rebuilt payload(s) and marked {} package(s) reproducible in catalog {catalog}",
                    packages.len()
                );
            }
            ReproducibilityCommand::MarkNonReproducible {
                repo,
                key,
                reason,
                package_id,
            } => {
                let (catalog, packages) =
                    mark_non_reproducible(&repo, &key, &package_id, reason.as_deref())?;
                println!(
                    "Marked {} package(s) non-reproducible in catalog {catalog}",
                    packages.len()
                );
            }
        },
        RepoCommand::ArchiveSources {
            repo,
            key,
            source_cache,
            package_id,
        } => {
            let (catalog, count) = archive_build_sources(&repo, &key, &source_cache, &package_id)?;
            println!("Archived {count} source object(s) for {package_id} in catalog {catalog}");
        }
        RepoCommand::Withdraw {
            repo,
            key,
            package_id,
        } => {
            withdraw_package(&repo, &key, &package_id)?;
            println!("Withdrawn {package_id}");
        }
        RepoCommand::Withdrawals {
            repo,
            trust_root,
            json,
        } => {
            let withdrawals =
                list_withdrawals(&repo, &pinned_publisher(&trust_root)?, &trust_root)?;
            if json {
                #[derive(Serialize)]
                struct Withdrawal {
                    id: String,
                    manifest_sha256: String,
                }
                print_json(
                    &withdrawals
                        .into_iter()
                        .map(|(id, manifest_sha256)| Withdrawal {
                            id,
                            manifest_sha256,
                        })
                        .collect::<Vec<_>>(),
                )?;
            } else {
                for (id, hash) in withdrawals {
                    println!("{id}\t{hash}");
                }
            }
        }
        RepoCommand::Sbom {
            repo,
            trust_root,
            profile,
            catalog,
            companions,
            format,
            include_provenance,
            output,
        } => {
            let document = crate::export_repo_sbom(
                &repo,
                &pinned_publisher(&trust_root)?,
                &trust_root,
                profile.as_deref(),
                catalog.as_deref(),
                &companions,
                format,
                include_provenance,
            )?;
            write_json_output(&document, output.as_deref())?;
        }
        RepoCommand::Csaf {
            repo,
            trust_root,
            profile,
            catalog,
            companions,
            output,
        } => {
            let document = crate::export_profile_csaf(
                &repo,
                &pinned_publisher(&trust_root)?,
                &trust_root,
                &profile,
                catalog.as_deref(),
                &companions,
                &crate::csaf::deterministic_timestamp()?,
            )?;
            write_json_output(&document, output.as_deref())?;
        }
        RepoCommand::Debuginfod {
            repo,
            trust_root,
            output,
        } => {
            let export = crate::export_debuginfod(
                &repo,
                &pinned_publisher(&trust_root)?,
                &trust_root,
                &output,
            )?;
            for conflict in &export.conflicts {
                eprintln!(
                    "Warning: {} of {} has the build ID of payload {}; buildid/{} keeps serving it",
                    conflict.path, conflict.package, conflict.kept, conflict.endpoint
                );
            }
            println!(
                "Wrote {} of {} debuginfod files for catalog {}",
                export.written, export.endpoints, export.catalog
            );
        }
        RepoCommand::Verify {
            repo,
            trust_root,
            catalog,
        } => {
            let check = release::verify_objects(
                &repo,
                &pinned_publisher(&trust_root)?,
                &trust_root,
                catalog.as_deref(),
            )?;
            println!(
                "Verified {} objects and {} sets of rebuild inputs in catalog {}",
                check.objects, check.rebuild_inputs, check.catalog
            );
        }
        RepoCommand::Gc {
            repo,
            trust_root,
            keep_catalogs,
            dry_run,
        } => {
            let report = release::gc_repository(
                &repo,
                &pinned_publisher(&trust_root)?,
                &trust_root,
                &keep_catalogs,
                dry_run,
            )?;
            let action = if dry_run { "Would remove" } else { "Removed" };
            for (kind, count) in &report.removed_by_kind {
                println!("  {kind}: {count}");
            }
            println!(
                "{action} {} unreachable object(s), {} bytes (catalog {})",
                report.objects, report.bytes, report.catalog
            );
        }
        RepoCommand::Export(command) => return server::run_export(command),
        RepoCommand::Client(command) => return client::run(command),
    }
    Ok(())
}

#[derive(Args)]
pub(super) struct TrustMembership {
    /// Root key: a public key file or command:DESCRIPTOR (repeat; replaces the root keys)
    #[arg(long, value_name = "PUBLIC_KEY")]
    root_key: Vec<PathBuf>,
    /// Root key signatures required (default: the previous version's, or 1)
    #[arg(long)]
    root_threshold: Option<usize>,
    /// Catalog key: a public key file or command:DESCRIPTOR (repeat; replaces the catalog keys)
    #[arg(long, value_name = "PUBLIC_KEY")]
    catalog_key: Vec<PathBuf>,
    /// Catalog key signatures required (default: the previous version's, or 1)
    #[arg(long)]
    catalog_threshold: Option<usize>,
    /// RFC 3339 UTC expiry, such as 2027-01-01T00:00:00Z (default: one year from now)
    #[arg(long)]
    expires: Option<String>,
}

impl TrustMembership {
    fn draft<'a>(&'a self, publisher: Option<&'a str>) -> crate::TrustDraft<'a> {
        crate::TrustDraft {
            publisher,
            root_keys: &self.root_key,
            root_threshold: self.root_threshold,
            catalog_keys: &self.catalog_key,
            catalog_threshold: self.catalog_threshold,
            expires: self.expires.as_deref(),
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
pub(super) enum ReproducibilityFilter {
    Unverified,
    Reproducible,
    NonReproducible,
}

impl From<ReproducibilityFilter> for ReproducibilityState {
    fn from(filter: ReproducibilityFilter) -> Self {
        match filter {
            ReproducibilityFilter::Unverified => Self::Unverified,
            ReproducibilityFilter::Reproducible => Self::Reproducible,
            ReproducibilityFilter::NonReproducible => Self::NonReproducible,
        }
    }
}

#[derive(Subcommand)]
pub(super) enum ReproducibilityCommand {
    /// List active attested packages and their reproducibility status
    List {
        /// Local repository to inspect
        #[arg(long)]
        repo: PathBuf,
        /// Pinned trust root of the publisher, which also names it
        #[arg(long)]
        trust_root: PathBuf,
        /// Filter packages by reproducibility status
        #[arg(long, value_enum)]
        status: Option<ReproducibilityFilter>,
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
    },
    /// Verify a rebuilt bundle against the current catalog and mark its build reproducible
    Verify {
        /// Local repository to update
        #[arg(long)]
        repo: PathBuf,
        /// Catalog key: PATH, file:PATH, or command:DESCRIPTOR (repeat to meet the catalog threshold)
        #[arg(long, value_name = "KEY", required = true)]
        key: Vec<PathBuf>,
        /// Local rebuilt bundle matching the admitted build
        #[arg(long)]
        bundle: PathBuf,
        /// Verify the bundle's matching statement under a separate builder key
        #[arg(long)]
        witness_key: Option<PathBuf>,
        /// Full package ID produced by the build
        package_id: String,
    },
    /// Record that an attested build could not be reproduced
    MarkNonReproducible {
        /// Local repository to update
        #[arg(long)]
        repo: PathBuf,
        /// Catalog key: PATH, file:PATH, or command:DESCRIPTOR (repeat to meet the catalog threshold)
        #[arg(long, value_name = "KEY", required = true)]
        key: Vec<PathBuf>,
        /// Optional concise note explaining why the build did not reproduce
        #[arg(long)]
        reason: Option<String>,
        /// Full package ID produced by the build
        package_id: String,
    },
}

#[derive(Subcommand)]
pub(super) enum TrustCommand {
    /// Create a repository's first trust root with one key as root and catalog key
    Init {
        #[arg(long)]
        repo: PathBuf,
        #[arg(long)]
        publisher: String,
        /// The only root and catalog key: PATH, file:PATH, or command:DESCRIPTOR
        #[arg(long, value_name = "KEY")]
        key: PathBuf,
        /// RFC 3339 UTC expiry, such as 2027-01-01T00:00:00Z (default: one year from now)
        #[arg(long)]
        expires: Option<String>,
    },
    /// Sign and store the next trust root version with local or external root keys
    Rotate {
        #[arg(long)]
        repo: PathBuf,
        #[command(flatten)]
        membership: TrustMembership,
        /// Root key that signs: PATH, file:PATH, or command:DESCRIPTOR (repeat)
        #[arg(long, value_name = "KEY", required = true)]
        key: Vec<PathBuf>,
    },
    /// Write the unsigned next trust root version for detached signing
    Draft {
        #[arg(long)]
        repo: PathBuf,
        /// Publisher name, required for a repository's first version
        #[arg(long)]
        publisher: Option<String>,
        #[command(flatten)]
        membership: TrustMembership,
        #[arg(short, long)]
        output: PathBuf,
    },
    /// Sign a trust root draft and write detached signatures
    Sign {
        #[arg(long)]
        draft: PathBuf,
        /// Root key that signs: PATH, file:PATH, or command:DESCRIPTOR (repeat)
        #[arg(long, value_name = "KEY", required = true)]
        key: Vec<PathBuf>,
        #[arg(short, long)]
        output: PathBuf,
    },
    /// Combine a draft with its signatures and store it as the next version
    Commit {
        #[arg(long)]
        repo: PathBuf,
        #[arg(long)]
        draft: PathBuf,
        /// Detached signatures from `cps repo trust sign` (repeat)
        #[arg(long)]
        signature: Vec<PathBuf>,
        /// Root key that also signs: PATH, file:PATH, or command:DESCRIPTOR (repeat)
        #[arg(long, value_name = "KEY")]
        key: Vec<PathBuf>,
    },
    /// Show a trust root file, or the newest version in a repository
    Show {
        /// A trust root file or a repository directory
        path: PathBuf,
    },
}

fn run_trust(command: TrustCommand) -> Result<()> {
    match command {
        TrustCommand::Init {
            repo,
            publisher,
            key,
            expires,
        } => {
            let path = crate::init_trust(&repo, &publisher, &key, expires.as_deref())?;
            println!("Created {}", path.display());
            print!("{}", crate::show_trust(&path)?);
        }
        TrustCommand::Rotate {
            repo,
            membership,
            key,
        } => {
            let path = crate::rotate_trust(&repo, &membership.draft(None), &key)?;
            println!("Created {}", path.display());
            print!("{}", crate::show_trust(&path)?);
        }
        TrustCommand::Draft {
            repo,
            publisher,
            membership,
            output,
        } => {
            let draft = crate::draft_trust(&repo, &membership.draft(publisher.as_deref()))?;
            write_new_file(&output, &draft)?;
            println!("Wrote {}", output.display());
        }
        TrustCommand::Sign { draft, key, output } => {
            write_new_file(&output, &crate::sign_trust(&draft, &key)?)?;
            println!("Wrote {}", output.display());
        }
        TrustCommand::Commit {
            repo,
            draft,
            signature,
            key,
        } => {
            let path = crate::commit_trust(&repo, &draft, &signature, &key)?;
            println!("Created {}", path.display());
            print!("{}", crate::show_trust(&path)?);
        }
        TrustCommand::Show { path } => print!("{}", crate::show_trust(&path)?),
    }
    Ok(())
}

fn write_new_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .with_context(|| format!("creating {}", path.display()))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}
