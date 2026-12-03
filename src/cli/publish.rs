use crate::BuildWitness;
use anyhow::Result;
use clap::Subcommand;
use std::path::PathBuf;

fn parse_witness(value: &str) -> std::result::Result<BuildWitness, String> {
    let (key, attestation) = value.split_once('=').ok_or("expected KEY=ATTESTATION")?;
    if key.is_empty() || attestation.is_empty() {
        return Err("witness key and attestation paths are required".to_owned());
    }
    Ok(BuildWitness {
        key: key.into(),
        attestation: attestation.into(),
    })
}

#[derive(Subcommand)]
pub(super) enum PublishCommand {
    /// Publish manifests and their payloads in one signed catalog update
    Manifests {
        /// Local repository to publish into
        #[arg(long)]
        repo: PathBuf,
        /// Prototype tree that holds the manifests' payloads at their action paths
        #[arg(long)]
        proto: PathBuf,
        /// Catalog key: PATH, file:PATH, or command:DESCRIPTOR (repeat to meet the catalog threshold)
        #[arg(long, value_name = "KEY", required = true)]
        key: Vec<PathBuf>,
        /// Manifests to publish
        #[arg(required = true)]
        manifests: Vec<PathBuf>,
    },
    /// Publish a signed build bundle after verifying its worker signature and reviewed recipe
    Bundle {
        /// Local repository to publish into
        #[arg(long)]
        repo: PathBuf,
        /// Catalog key: PATH, file:PATH, or command:DESCRIPTOR (repeat to meet the catalog threshold)
        #[arg(long, value_name = "KEY", required = true)]
        key: Vec<PathBuf>,
        /// Public key of the build worker that signed the bundle's attestation
        #[arg(long)]
        builder_key: PathBuf,
        /// SHA-256 of the reviewed build recipe
        #[arg(long)]
        recipe_sha256: String,
        /// Another worker's public key and its attestation for the same build
        #[arg(long, value_name = "KEY=ATTESTATION", value_parser = parse_witness)]
        witness: Vec<BuildWitness>,
        /// Cache of verified source files to include in the publication
        #[arg(long)]
        source_cache: Option<PathBuf>,
        /// Build bundle from cps build --key
        bundle: PathBuf,
    },
    /// Commit a set of reviewed build bundles and withdrawals as one signed catalog
    Release {
        /// Local repository to publish into
        #[arg(long)]
        repo: PathBuf,
        /// Catalog key: PATH, file:PATH, or command:DESCRIPTOR (repeat to meet the catalog threshold)
        #[arg(long, value_name = "KEY", required = true)]
        key: Vec<PathBuf>,
        /// Cache of verified source files to include in the publication
        #[arg(long)]
        source_cache: Option<PathBuf>,
        /// Store the signed candidate without advancing the current catalog
        #[arg(long, conflicts_with = "expect_catalog")]
        prepare: bool,
        /// Publish only if the candidate equals this previously tested catalog
        #[arg(long, value_name = "SHA256")]
        expect_catalog: Option<String>,
        release: PathBuf,
    },
}

/// Membership of the next trust root version. Omitted keys and thresholds
/// keep the previous version's values.
pub(super) fn run(command: PublishCommand) -> Result<()> {
    match command {
        PublishCommand::Manifests {
            repo,
            proto,
            key,
            manifests,
        } => {
            for id in crate::repo::publish_packages(crate::repo::PublishRequest {
                repo: &repo,
                keys: &key,
                input: crate::repo::PackageInput::Manifests {
                    proto: &proto,
                    paths: &manifests,
                },
            })? {
                println!("Published {id}");
            }
        }
        PublishCommand::Bundle {
            repo,
            key,
            builder_key,
            recipe_sha256,
            witness,
            source_cache,
            bundle,
        } => {
            for id in crate::repo::publish_packages(crate::repo::PublishRequest {
                repo: &repo,
                keys: &key,
                input: crate::repo::PackageInput::Bundle {
                    bundle: &bundle,
                    builder_key: &builder_key,
                    reviewed_recipe: &recipe_sha256,
                    witnesses: &witness,
                    source_cache: source_cache.as_deref(),
                },
            })? {
                println!("Published {id}");
            }
        }
        PublishCommand::Release {
            repo,
            key,
            source_cache,
            prepare,
            expect_catalog,
            release,
        } => {
            let mode = if prepare {
                crate::ReleaseMode::Prepare
            } else if let Some(hash) = &expect_catalog {
                crate::ReleaseMode::RequireCandidate(hash)
            } else {
                crate::ReleaseMode::Publish
            };
            let hash = crate::repo::publish_release(crate::repo::PublishRequest {
                repo: &repo,
                keys: &key,
                input: crate::repo::ReleaseInput {
                    document: &release,
                    source_cache: source_cache.as_deref(),
                    mode,
                },
            })?;
            println!(
                "{} catalog {hash}",
                if prepare { "Prepared" } else { "Published" }
            );
        }
    }
    Ok(())
}
