use crate::{pinned_publisher, release};
use anyhow::{Context, Result};
use clap::{Args, Subcommand};
use std::path::{Path, PathBuf};

#[derive(Subcommand)]
pub(in crate::cli) enum ServerCommand {
    /// Create a private publishing workspace with separate CPS and TUF keys
    Init {
        #[arg(long)]
        publisher: String,
        /// New directory for the publishing repository, keys, and public trust roots
        #[arg(short, long)]
        output: PathBuf,
    },
    /// Sign the current catalog with TUF and publish it to a web root
    #[command(after_help = DEPLOY_EXAMPLES)]
    Deploy {
        #[command(flatten)]
        publication: PublicationArgs,
        /// Exact current catalog to deploy (default: the current catalog)
        #[arg(long, value_name = "SHA256")]
        catalog: Option<String>,
        /// Sign this list of public mirrors for clients (default: WORKSPACE/mirrors.kdl, if present)
        #[arg(long, value_name = "FILE")]
        mirror_list: Option<PathBuf>,
        /// Also serve this earlier catalog and its packages, such as one that
        /// published recipes pin as their toolchain (repeatable)
        #[arg(long = "retain-catalog", value_name = "SHA256")]
        retained: Vec<String>,
        /// How long the targets and snapshot metadata are valid
        #[arg(long, value_name = "LIFETIME", default_value = "30d", value_parser = release::parse_lifetime)]
        targets_lifetime: std::time::Duration,
        /// Signatures required on each objects-* delegation, from the
        /// KEY_DIR/objects.* keys (default keys: the first targets key)
        #[arg(long, default_value = "1")]
        objects_threshold: std::num::NonZeroU64,
        /// For a web root whose publication record was lost: the highest
        /// metadata version it already serves, from trusted records
        #[arg(long, value_name = "VERSION")]
        initial_version: Option<u64>,
    },
    /// Re-sign a deployed web root's timestamp, and its snapshot before it expires
    #[command(after_help = REFRESH_EXAMPLES)]
    Refresh {
        #[command(flatten)]
        publication: PublicationArgs,
        /// Refuse unless the web root serves this catalog SHA-256
        #[arg(long)]
        catalog: Option<String>,
    },
    /// Copy a deployed web root into a verified full replica
    #[command(after_help = REPLICATE_EXAMPLES)]
    Replicate {
        /// The original signed TUF root that clients pin
        #[arg(long)]
        tuf_root: PathBuf,
        /// Replica web root to create or update
        #[arg(short, long)]
        output: PathBuf,
        /// Source web root: an https:// base URL, or an absolute path on this host
        source: String,
    },
    /// Print an NGINX server for a web root, a replica, or a LAN cache
    #[command(after_help = NGINX_EXAMPLES)]
    NginxConfig {
        /// HTTPS host name of the server
        #[arg(long)]
        host: String,
        /// TLS certificate chain
        #[arg(long)]
        tls_cert: PathBuf,
        /// TLS private key
        #[arg(long)]
        tls_key: PathBuf,
        /// Serve this web root or replica from disk, under PREFIX (default /) (repeat for several publishers)
        #[arg(
            long,
            value_name = "[PREFIX=]DIR",
            required_unless_present = "cache_dir",
            conflicts_with = "cache_dir"
        )]
        web_root: Vec<String>,
        /// Run a read-through cache that stores files in this directory
        #[arg(long, value_name = "DIR", requires = "upstream")]
        cache_dir: Option<PathBuf>,
        /// Base URL of a web root to cache, such as https://packages.example.org/canopa, under PREFIX (default /) (repeat for several publishers)
        #[arg(long, value_name = "[PREFIX=]URL", requires = "cache_dir")]
        upstream: Vec<String>,
        /// Largest size of the cache
        #[arg(long, default_value = "20g", requires = "cache_dir")]
        max_size: String,
        /// CA certificates that verify the upstream server
        #[arg(
            long,
            default_value = "/etc/ssl/certs/ca-certificates.crt",
            requires = "cache_dir"
        )]
        ca_bundle: PathBuf,
    },
}

pub(super) fn run(command: ServerCommand) -> Result<()> {
    match command {
        ServerCommand::Init { publisher, output } => {
            release::init_publisher(&output, &publisher)?;
            println!("Initialized publisher {publisher} in {}", output.display());
        }
        ServerCommand::Deploy {
            publication,
            catalog,
            mirror_list,
            retained,
            targets_lifetime,
            objects_threshold,
            initial_version,
        } => {
            let paths = publication.resolve()?;
            let mirror_list = mirror_list.or_else(|| {
                publication
                    .workspace
                    .as_ref()
                    .map(|workspace| workspace.join("mirrors.kdl"))
                    .filter(|path| path.exists())
            });
            println!(
                "{}",
                release::deploy_mirror(
                    &release::Publication {
                        repo: &paths.repo,
                        output: &publication.output,
                        tuf_root: &paths.tuf_root,
                        active_tuf_root: publication.active_tuf_root.as_deref(),
                        trust_root: &paths.trust_root,
                        keys: &paths.key_dir,
                        mirror_list: mirror_list.as_deref(),
                        retained: &retained,
                        lifetimes: release::Lifetimes {
                            targets: targets_lifetime,
                            snapshot: publication.snapshot_lifetime,
                            timestamp: publication.timestamp_lifetime,
                        },
                        objects_threshold,
                        initial_version,
                    },
                    catalog.as_deref(),
                )?
            );
        }
        ServerCommand::Refresh {
            publication,
            catalog,
        } => {
            let paths = publication.resolve()?;
            println!(
                "{}",
                release::refresh_mirror(
                    &release::Publication {
                        repo: &paths.repo,
                        output: &publication.output,
                        tuf_root: &paths.tuf_root,
                        active_tuf_root: publication.active_tuf_root.as_deref(),
                        trust_root: &paths.trust_root,
                        keys: &paths.key_dir,
                        mirror_list: None,
                        retained: &[],
                        lifetimes: release::Lifetimes {
                            snapshot: publication.snapshot_lifetime,
                            timestamp: publication.timestamp_lifetime,
                            ..release::Lifetimes::default()
                        },
                        objects_threshold: std::num::NonZeroU64::MIN,
                        initial_version: None,
                    },
                    catalog.as_deref()
                )?
            );
        }
        ServerCommand::Replicate {
            tuf_root,
            output,
            source,
        } => println!("{}", release::replicate(&source, &tuf_root, &output)?),
        ServerCommand::NginxConfig {
            host,
            tls_cert,
            tls_key,
            web_root,
            cache_dir,
            upstream,
            max_size,
            ca_bundle,
        } => {
            let server = release::WebServer {
                host: &host,
                certificate: &tls_cert,
                key: &tls_key,
            };
            let mounts = |specs: &[String]| {
                specs
                    .iter()
                    .map(|spec| release::Mount::parse(spec))
                    .collect::<Result<Vec<_>>>()
            };
            let roots = mounts(&web_root)?;
            let roots = roots
                .iter()
                .map(|mount| release::Mount {
                    prefix: mount.prefix.clone(),
                    source: Path::new(&mount.source),
                })
                .collect::<Vec<_>>();
            let upstreams = mounts(&upstream)?;
            let upstreams = upstreams
                .iter()
                .map(|mount| release::Mount {
                    prefix: mount.prefix.clone(),
                    source: mount.source.as_str(),
                })
                .collect::<Vec<_>>();
            let config = match &cache_dir {
                None => release::WebConfig::Static { roots: &roots },
                Some(directory) => release::WebConfig::Cache {
                    directory,
                    upstreams: &upstreams,
                    max_size: &max_size,
                    ca_bundle: &ca_bundle,
                },
            };
            print!("{}", release::nginx_config(&server, &config)?);
        }
    }
    Ok(())
}

#[derive(Subcommand)]
pub(in crate::cli) enum ExportCommand {
    /// Export signed catalogs and their objects for TUF signing
    Export {
        #[arg(long)]
        repo: PathBuf,
        /// Pinned trust root of the publisher, which also names it
        #[arg(long)]
        trust_root: PathBuf,
        #[arg(short, long)]
        output: PathBuf,
        /// Include a historical catalog and its objects in this mirror release
        #[arg(long = "retain-catalog")]
        retained: Vec<String>,
        /// Export byte-level payload patches against an earlier catalog
        #[arg(long = "delta-from", value_name = "SHA256")]
        delta_from: Vec<String>,
        /// Export an exact catalog to a separate archive mirror
        #[arg(long, value_name = "SHA256", conflicts_with_all = ["retained", "delta_from"])]
        archive_catalog: Option<String>,
        /// Include archived build sources as TUF targets
        #[arg(long)]
        include_sources: bool,
        /// Sign this list of public mirrors (kind="mirror-list") for clients
        #[arg(long, value_name = "FILE", conflicts_with = "archive_catalog")]
        mirror_list: Option<PathBuf>,
    },
    /// Sign an exported mirror with sharded TUF targets metadata
    SignExport {
        /// The mirror's active signed TUF root metadata
        #[arg(long)]
        tuf_root: PathBuf,
        /// Targets role key: PATH, file:PATH, or command:DESCRIPTOR (repeat to meet the threshold)
        #[arg(long, value_name = "KEY", required = true)]
        targets_key: Vec<PathBuf>,
        /// Snapshot role key: PATH, file:PATH, or command:DESCRIPTOR (repeatable)
        #[arg(long, value_name = "KEY", required = true)]
        snapshot_key: Vec<PathBuf>,
        /// Timestamp role key: PATH, file:PATH, or command:DESCRIPTOR (repeatable)
        #[arg(long, value_name = "KEY", required = true)]
        timestamp_key: Vec<PathBuf>,
        /// Key for the objects-* delegations (repeatable; default: the first targets key)
        #[arg(long, value_name = "KEY")]
        objects_key: Vec<PathBuf>,
        /// Signatures required on each objects-* delegation
        #[arg(long, default_value = "1")]
        objects_threshold: std::num::NonZeroU64,
        /// Version of the new targets, snapshot, and timestamp metadata, above every published version
        #[arg(long)]
        version: std::num::NonZeroU64,
        /// Targets and snapshot expiry: an RFC 3339 time, such as 2027-01-01T00:00:00Z
        #[arg(long, value_name = "TIME")]
        release_expires: String,
        /// Timestamp expiry: an RFC 3339 time, such as 2026-12-08T00:00:00Z
        #[arg(long, value_name = "TIME")]
        timestamp_expires: String,
        /// New directory for the signed metadata and targets
        #[arg(short, long)]
        output: PathBuf,
        /// Directory written by `cps repo export`
        export: PathBuf,
    },
    /// Re-sign the timestamp, and optionally the snapshot, of a published mirror
    RefreshMetadata {
        /// The mirror's active signed TUF root metadata
        #[arg(long)]
        tuf_root: PathBuf,
        /// The published versioned snapshot metadata, such as 7.snapshot.json
        #[arg(long)]
        snapshot: PathBuf,
        /// Timestamp role key: PATH, file:PATH, or command:DESCRIPTOR (repeatable)
        #[arg(long, value_name = "KEY", required = true)]
        timestamp_key: Vec<PathBuf>,
        /// Also re-sign the snapshot with this key (repeatable)
        #[arg(long, value_name = "KEY", requires = "snapshot_expires")]
        snapshot_key: Vec<PathBuf>,
        /// Expiry of the re-signed snapshot: an RFC 3339 time, such as 2027-01-01T00:00:00Z
        #[arg(long, value_name = "TIME", requires = "snapshot_key")]
        snapshot_expires: Option<String>,
        /// Version of the new timestamp and any re-signed snapshot, above the snapshot's version and every published timestamp version
        #[arg(long)]
        version: std::num::NonZeroU64,
        /// Timestamp expiry: an RFC 3339 time, such as 2026-12-08T00:00:00Z
        #[arg(long, value_name = "TIME")]
        timestamp_expires: String,
        /// New directory for timestamp.json and any re-signed snapshot
        #[arg(short, long)]
        output: PathBuf,
    },
}

pub(super) fn run_export(command: ExportCommand) -> Result<()> {
    match command {
        ExportCommand::Export {
            repo,
            trust_root,
            output,
            retained,
            delta_from,
            include_sources,
            archive_catalog,
            mirror_list,
        } => {
            let publisher = pinned_publisher(&trust_root)?;
            let hash = if let Some(catalog) = archive_catalog {
                release::export_archive(
                    &repo,
                    &publisher,
                    &trust_root,
                    &output,
                    &catalog,
                    include_sources,
                )?
            } else if !delta_from.is_empty() {
                release::export_with_deltas(
                    &repo,
                    &publisher,
                    &trust_root,
                    &output,
                    &retained,
                    include_sources,
                    &delta_from,
                )?
            } else if include_sources {
                release::export_with_sources(&repo, &publisher, &trust_root, &output, &retained)?
            } else {
                release::export_with_retained(&repo, &publisher, &trust_root, &output, &retained)?
            };
            if let Some(list) = mirror_list {
                release::export_mirror_list(&output, &list)?;
            }
            println!("Exported {hash}");
        }
        ExportCommand::SignExport {
            tuf_root,
            targets_key,
            snapshot_key,
            timestamp_key,
            objects_key,
            objects_threshold,
            version,
            release_expires,
            timestamp_expires,
            output,
            export,
        } => release::sign_export(release::SignExport {
            root: &tuf_root,
            export: &export,
            checked: &release::CheckedTargets::new(),
            output: &output,
            keys: release::ReleaseKeys {
                targets: &targets_key,
                snapshot: &snapshot_key,
                timestamp: &timestamp_key,
                objects: &objects_key,
                objects_threshold,
            },
            version,
            release_expires: &release_expires,
            timestamp_expires: &timestamp_expires,
        })?,
        ExportCommand::RefreshMetadata {
            tuf_root,
            snapshot,
            timestamp_key,
            snapshot_key,
            snapshot_expires,
            version,
            timestamp_expires,
            output,
        } => release::refresh_metadata(release::RefreshMetadata {
            root: &tuf_root,
            snapshot: &snapshot,
            output: &output,
            timestamp_keys: &timestamp_key,
            snapshot_keys: &snapshot_key,
            version,
            snapshot_expires: snapshot_expires.as_deref(),
            timestamp_expires: &timestamp_expires,
        })?,
    }
    Ok(())
}

const DEPLOY_EXAMPLES: &str = "Examples:
  cps repo deploy --workspace /srv/cps-signing/canopa -o /srv/cps-www/canopa
  cps repo deploy --repo repo --tuf-root root.json --trust-root trust/1.json \\
      --key-dir keys --catalog SHA256 -o /srv/cps-www/canopa

The private record of published versions is .tuf-publication.json in the
publishing repository. Back it up with the repository.";

const REFRESH_EXAMPLES: &str = "Examples:
  cps repo refresh --workspace /srv/cps-signing/canopa -o /srv/cps-www/canopa

A refresh re-signs the deployed catalog, even after a newer one is published
but not yet deployed. It needs only the timestamp key, and the snapshot key
when the snapshot would expire first. Enable cps-repo-refresh@NAME.timer to
run it daily.";

const REPLICATE_EXAMPLES: &str = "Examples:
  cps repo replicate --tuf-root canopa-root.json -o /srv/cps-www/canopa \\
      https://packages.example.org/canopa
  cps repo replicate --tuf-root canopa-root.json -o /srv/replica/canopa /srv/cps-www/canopa

The replica keeps serving its last verified release when the source is
unreachable or serves expired, forged, or older metadata.
Enable cps-repo-replicate@NAME.timer to run it every 15 minutes.";

const NGINX_EXAMPLES: &str = "Examples:
  cps repo nginx-config --host packages.example.org --tls-cert cert.pem \\
      --tls-key key.pem --web-root /canopa=/srv/cps-www/canopa \\
      --web-root /runtime=/srv/cps-www/runtime
  cps repo nginx-config --host packages.lan.example.org --tls-cert cert.pem \\
      --tls-key key.pem --cache-dir /var/cache/nginx/cps \\
      --upstream /canopa=https://packages.example.org/canopa --max-size 50g

Each publisher is served under its PREFIX, so a client's mirror URL is
https://HOST/PREFIX. Generate one server for each host, listing all of its
publishers. Include the output in NGINX's http block and run nginx -t.";

/// The publishing repository, roots, and keys behind one web root.
#[derive(Args)]
pub(in crate::cli) struct PublicationArgs {
    /// Workspace created by `cps repo init`, which supplies the defaults below
    #[arg(long, value_name = "DIR")]
    workspace: Option<PathBuf>,
    /// Publishing repository (default: WORKSPACE/repo)
    #[arg(long)]
    repo: Option<PathBuf>,
    /// Original signed TUF root that clients pin (default: WORKSPACE/tuf-root.json)
    #[arg(long)]
    tuf_root: Option<PathBuf>,
    /// Rotated TUF root to sign with (default: the newest root the web root publishes, else --tuf-root)
    #[arg(long)]
    active_tuf_root: Option<PathBuf>,
    /// Publisher trust root that clients pin (default: WORKSPACE/repo/trust/1.json)
    #[arg(long)]
    trust_root: Option<PathBuf>,
    /// TUF role keys: ROLE.pem, ROLE.der, ROLE.signer.kdl, or ROLE-NAME.* (default: WORKSPACE/keys/tuf)
    #[arg(long, value_name = "DIR")]
    key_dir: Option<PathBuf>,
    /// How long each timestamp is valid, such as 7d or 12h
    #[arg(long, value_name = "LIFETIME", default_value = "7d", value_parser = release::parse_lifetime)]
    timestamp_lifetime: std::time::Duration,
    /// How long a re-signed snapshot is valid
    #[arg(long, value_name = "LIFETIME", default_value = "30d", value_parser = release::parse_lifetime)]
    snapshot_lifetime: std::time::Duration,
    /// HTTPS document directory that serves the repository
    #[arg(short, long)]
    output: PathBuf,
}

struct ResolvedPublication {
    repo: PathBuf,
    tuf_root: PathBuf,
    trust_root: PathBuf,
    key_dir: PathBuf,
}

impl PublicationArgs {
    fn resolve(&self) -> Result<ResolvedPublication> {
        let default = |value: &Option<PathBuf>, relative: &str, flag: &str| {
            value
                .clone()
                .or_else(|| {
                    self.workspace
                        .as_ref()
                        .map(|workspace| workspace.join(relative))
                })
                .with_context(|| format!("pass --workspace or {flag}"))
        };
        Ok(ResolvedPublication {
            repo: default(&self.repo, "repo", "--repo")?,
            tuf_root: default(&self.tuf_root, "tuf-root.json", "--tuf-root")?,
            trust_root: default(&self.trust_root, "repo/trust/1.json", "--trust-root")?,
            key_dir: default(&self.key_dir, "keys/tuf", "--key-dir")?,
        })
    }
}
