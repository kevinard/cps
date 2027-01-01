use super::super::transaction::load_plan;
use crate::system::System;
use crate::transport::MirrorAuth;
use crate::{pinned_publisher, release};
use anyhow::Result;
use clap::{Args, Subcommand};
use std::path::PathBuf;

/// Optional TLS and bearer authentication flags for HTTPS mirrors.
#[derive(Args, Default)]
pub(in crate::cli) struct MirrorAuthArgs {
    /// Additional PEM CA bundle trusted when connecting to HTTPS mirrors
    #[arg(long, value_name = "FILE")]
    ca_cert: Option<PathBuf>,
    /// Client TLS certificate PEM file for mTLS authentication
    #[arg(long, value_name = "FILE", requires = "client_key")]
    client_cert: Option<PathBuf>,
    /// Client TLS private key PEM file for mTLS authentication (mode 0600)
    #[arg(long, value_name = "FILE", requires = "client_cert")]
    client_key: Option<PathBuf>,
    /// File containing an HTTP Bearer token for authenticated mirrors (mode 0600)
    #[arg(long, value_name = "FILE")]
    bearer_token_file: Option<PathBuf>,
}

impl MirrorAuthArgs {
    pub(in crate::cli) fn resolve(self) -> Result<Option<MirrorAuth>> {
        let absolutize = |path: Option<PathBuf>| -> Result<Option<PathBuf>> {
            path.map(|p| {
                if p.is_absolute() {
                    Ok(p)
                } else {
                    Ok(std::env::current_dir()?.join(p))
                }
            })
            .transpose()
        };
        let auth = MirrorAuth {
            ca_cert: absolutize(self.ca_cert)?,
            client_cert: absolutize(self.client_cert)?,
            client_key: absolutize(self.client_key)?,
            bearer_token_file: absolutize(self.bearer_token_file)?,
        };
        if auth.is_empty() {
            return Ok(None);
        }
        auth.validate()?;
        Ok(Some(auth))
    }
}

#[derive(Subcommand)]
pub(in crate::cli) enum ClientCommand {
    /// Verify and cache a release from a TUF mirror
    Sync {
        /// Local cache repository to update
        #[arg(long)]
        repo: PathBuf,
        /// Trusted TUF root metadata of the mirror
        #[arg(long)]
        tuf_root: PathBuf,
        #[command(flatten)]
        mirror: MirrorUrls,
        #[command(flatten)]
        auth: MirrorAuthArgs,
        /// Pinned trust root of the publisher, which also names it
        #[arg(long)]
        trust_root: PathBuf,
        /// Check the signed catalog against this installed image before promotion
        #[arg(long = "root", value_name = "IMAGE")]
        image: Option<PathBuf>,
        /// Cache the catalog, manifests, and build evidence without downloading payloads
        #[arg(long)]
        index_only: bool,
        /// Require this catalog to be current or retained in the signed mirror release
        #[arg(long = "require-catalog", value_name = "SHA256")]
        required_catalogs: Vec<String>,
        /// Sync an exact catalog from a separate archive mirror into a dedicated cache
        #[arg(long, value_name = "SHA256", conflicts_with_all = ["image", "required_catalogs"])]
        archive_catalog: Option<String>,
    },
    /// Verify a signed release profile and its pinned companion catalogs from TUF mirrors
    SyncProfile {
        /// Image configuration with mirror settings for every publisher
        #[arg(long)]
        config: PathBuf,
        /// Check the signed catalogs against this installed image before promotion
        #[arg(long = "root", value_name = "IMAGE")]
        image: Option<PathBuf>,
        /// Cache the catalogs, manifests, and build evidence without downloading payloads
        #[arg(long)]
        index_only: bool,
        /// Fetch the signed profile's selected payloads before promoting it
        #[arg(long, conflicts_with = "index_only")]
        profile_payloads: bool,
    },
    /// Remove unused payload files from a TUF mirror cache
    PruneCache {
        #[arg(long)]
        repo: PathBuf,
        /// Pinned trust root of the publisher, which also names it
        #[arg(long)]
        trust_root: PathBuf,
        /// Also retain payloads from this historical catalog
        #[arg(long = "keep-catalog")]
        catalogs: Vec<String>,
        /// Keep payloads for this image's installed packages and current profile
        #[arg(long = "keep-root", value_name = "IMAGE")]
        images: Vec<PathBuf>,
        /// Keep payloads used by this saved plan
        #[arg(long = "keep-plan")]
        plans: Vec<PathBuf>,
        /// Keep the locked packages and payloads for this publisher
        #[arg(long = "keep-lock")]
        locks: Vec<PathBuf>,
        /// Retain the roots registered in this installed system's boot configuration
        #[arg(long = "config", value_name = "CONFIG")]
        system_config: Option<PathBuf>,
        /// List the files that would be removed without removing them
        #[arg(short = 'n', long)]
        dry_run: bool,
    },
}

pub(super) fn run(command: ClientCommand) -> Result<()> {
    match command {
        ClientCommand::Sync {
            repo,
            tuf_root,
            mirror,
            auth,
            trust_root,
            index_only,
            image,
            required_catalogs,
            archive_catalog,
        } => {
            let publisher = pinned_publisher(&trust_root)?;
            let mirror = mirror.resolve()?;
            let auth = auth.resolve()?;
            let target = match &archive_catalog {
                Some(catalog) => release::SyncTarget::Archive(catalog),
                None => release::SyncTarget::Current {
                    image: image.as_deref(),
                    required: &required_catalogs,
                },
            };
            let hash = release::sync_release(release::SyncRequest {
                repo: &repo,
                trusted_root: &tuf_root,
                sources: release::MirrorSources::explicit(mirror).with_auth(auth),
                publisher: &publisher,
                trust_key: &trust_root,
                index_only,
                target,
            })?;
            println!("Synchronized {hash}");
        }
        ClientCommand::SyncProfile {
            config,
            index_only,
            profile_payloads,
            image,
        } => {
            let payloads = if profile_payloads {
                release::ProfilePayloads::Composition
            } else if index_only {
                release::ProfilePayloads::IndexOnly
            } else {
                release::ProfilePayloads::All
            };
            let synchronized =
                release::sync_profile_with_payloads(&config, payloads, image.as_deref())?;
            println!("Synchronized {}", synchronized);
        }
        ClientCommand::PruneCache {
            repo,
            trust_root,
            catalogs,
            images,
            plans,
            locks,
            system_config,
            dry_run,
        } => {
            let publisher = pinned_publisher(&trust_root)?;
            let apply = !dry_run;
            let plans = plans
                .iter()
                .map(|path| load_plan(path))
                .collect::<Result<Vec<_>>>()?;
            let locks = locks
                .iter()
                .map(|path| crate::read_image_lock(path))
                .collect::<Result<Vec<_>>>()?;
            let keep = release::CacheRetention {
                catalogs: &catalogs,
                images: &images,
                plans: &plans,
            };
            let report = if let Some(config) = system_config {
                let system = System::load(&config)?;
                system.prune_cache(
                    &system.lock()?,
                    release::CachePrune {
                        repo: &repo,
                        publisher: &publisher,
                        trust_key: &trust_root,
                        keep,
                        locks: &locks,
                        apply,
                    },
                )?
            } else {
                release::prune_payloads_with_locks(
                    &repo,
                    &publisher,
                    &trust_root,
                    keep,
                    &locks,
                    apply,
                )?
            };
            for root in &report.registered_roots {
                print!(
                    "Keep {} package payload(s) for {}",
                    root.package_payloads, root.id
                );
                if let Some(catalog) = &root.catalog {
                    print!(" and catalog {catalog}");
                }
                println!();
            }
            for (hash, length) in &report.blobs {
                println!("{hash}\t{length}");
            }
            for (pack, length) in &report.packs {
                println!("{pack}\t{length}");
            }
            let action = if apply { "Removed" } else { "Would remove" };
            println!(
                "{action} {} payload file(s), {} bytes",
                report.blobs.len() + report.packs.len(),
                report.bytes
            );
        }
    }
    Ok(())
}

/// A TUF mirror location: one base URL, or separate metadata and targets URLs.
#[derive(Args)]
pub(in crate::cli) struct MirrorUrls {
    /// Base URL of the mirror, containing metadata/ and targets/
    #[arg(long, conflicts_with_all = ["metadata", "targets"], required_unless_present = "metadata")]
    url: Option<String>,
    /// URL of the mirror's metadata directory, when it is not under --url
    #[arg(long, requires = "targets")]
    metadata: Option<String>,
    /// URL of the mirror's targets directory, when it is not under --url
    #[arg(long, requires = "metadata")]
    targets: Option<String>,
    /// Additional base URL for the same signed mirror (repeat in preference order, at most 4)
    #[arg(long = "fallback-url", value_name = "URL")]
    fallback_urls: Vec<String>,
}

impl MirrorUrls {
    fn resolve(self) -> Result<release::Mirror> {
        match (self.url, self.metadata, self.targets) {
            (Some(base), _, _) => release::Mirror::from_base(&base),
            (None, Some(metadata), Some(targets)) => release::Mirror::new(&metadata, &targets),
            _ => unreachable!("clap requires --url or --metadata with --targets"),
        }?
        .with_fallbacks(&self.fallback_urls)
    }
}
