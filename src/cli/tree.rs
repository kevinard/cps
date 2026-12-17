use std::{collections::BTreeMap, path::PathBuf};

use anyhow::Result;
use clap::{Args, Subcommand};

use crate::tree::{
    TreeContext, TreeOverrides,
    build::{TreeBuildOptions, build_image, build_tree, try_build, update_pins},
    bump::bump_recipe,
    lint::{check_tree, lint_tree},
    tracks::{mint_track, resign_track},
};

use super::{Exit, args::parse_repository};

/// Common location overrides shared by every `cps tree` subcommand.
#[derive(Args)]
pub(super) struct TreeArgs {
    /// Path to repo.kdl (default: search current and parent directories)
    #[arg(long)]
    config: Option<PathBuf>,
    /// Override the tree cache directory [default: $CPS_TREE_CACHE or .cache]
    #[arg(long)]
    cache: Option<PathBuf>,
    /// Override an upstream publisher's cache directory (repeatable)
    #[arg(long = "upstream", value_name = "PUBLISHER=CACHE_DIR", value_parser = parse_repository)]
    upstreams: Vec<(String, PathBuf)>,
}

impl TreeArgs {
    fn load(&self, key: Option<PathBuf>) -> Result<TreeContext> {
        let upstreams: BTreeMap<String, PathBuf> = self.upstreams.iter().cloned().collect();
        TreeContext::load(
            self.config.as_deref(),
            &TreeOverrides {
                cache: self.cache.clone(),
                key,
                upstreams,
            },
        )
    }
}

#[derive(Subcommand)]
pub(super) enum TreeCommand {
    /// Verify recipe pins, build order, and manifest rules offline
    Check {
        #[command(flatten)]
        tree: TreeArgs,
        /// Also verify downloaded source pins against .cache/distfiles
        #[arg(long)]
        distfiles: bool,
    },
    /// Enforce manifest publisher, forbidden prefixes, placeholders, and track suffixes
    Lint {
        #[command(flatten)]
        tree: TreeArgs,
    },
    /// Increment a recipe's revision for main or the active numeric release track
    Bump {
        #[command(flatten)]
        tree: TreeArgs,
        /// Recipe files, directories, or CATEGORY/NAME identifiers to bump
        #[arg(required = true, value_name = "RECIPE")]
        recipes: Vec<PathBuf>,
    },
    /// Download missing sources into .cache/distfiles and refresh manifest and source pins
    UpdatePins {
        #[command(flatten)]
        tree: TreeArgs,
        /// Recipe paths to update (default: all recipes)
        #[arg(value_name = "PATH")]
        paths: Vec<PathBuf>,
    },
    /// Build and sign one recipe against live catalogs without publishing
    Try {
        #[command(flatten)]
        tree: TreeArgs,
        /// Recipe to build (CATEGORY/NAME or path)
        recipe: String,
    },
    /// Build and publish new or changed recipes in dependency order
    Build {
        #[command(flatten)]
        tree: TreeArgs,
        /// Catalog signing key [default: $CPS_TREE_KEY or .cache/keys/<publisher>.der]
        #[arg(long, value_name = "KEY")]
        key: Option<PathBuf>,
        /// Maximum concurrent recipe builds [default: $CPS_TREE_JOBS or 1]
        #[arg(short = 'j', long, value_name = "JOBS", value_parser = parse_jobs)]
        jobs: Option<usize>,
        /// Parallel build jobs per recipe (CPS_BUILD_JOBS) [default: $CPS_TREE_BUILD_JOBS or auto]
        #[arg(long, value_name = "JOBS", value_parser = parse_build_jobs)]
        build_jobs: Option<u32>,
        /// Continue building independent recipes after a failure
        #[arg(long)]
        keep_going: bool,
        /// Build every changed recipe twice and require identical outputs
        #[arg(long)]
        check_reproducible: bool,
        /// Optional subset of recipes (CATEGORY/NAME) and their transitive predecessors
        #[arg(value_name = "RECIPE")]
        recipes: Vec<String>,
    },
    /// Branch a numeric release track repository, Git branch, and tag from rolling
    MintTrack {
        #[command(flatten)]
        tree: TreeArgs,
        /// Catalog signing key [default: $CPS_TREE_KEY or .cache/keys/<publisher>.der]
        #[arg(long, value_name = "KEY")]
        key: Option<PathBuf>,
        /// Numeric track name (for example 2027)
        name: String,
    },
    /// Propagate newer trust roots from a source repository and re-sign the track catalog
    Resign {
        #[command(flatten)]
        tree: TreeArgs,
        /// Catalog signing key [default: $CPS_TREE_KEY or .cache/keys/<publisher>.der]
        #[arg(long, value_name = "KEY")]
        key: Option<PathBuf>,
        /// Repository holding the rotated trust root history [default: .cache/rolling/repo]
        #[arg(long)]
        source_repo: Option<PathBuf>,
    },
    /// Install published packages into a scratch image and verify runtime and pristine integrity
    Image {
        #[command(flatten)]
        tree: TreeArgs,
        /// Scratch image root directory (default: .cache/image)
        #[arg(long)]
        root: Option<PathBuf>,
        /// Packages to install (default: all published non-build/* packages)
        #[arg(value_name = "PACKAGE")]
        packages: Vec<String>,
    },
}

pub(super) fn run(command: TreeCommand) -> Result<Exit> {
    match command {
        TreeCommand::Check { tree, distfiles } => {
            let ctx = tree.load(None)?;
            let report = check_tree(&ctx, distfiles)?;
            for warning in &report.warnings {
                eprintln!("cps: {warning}");
            }
            for stale in &report.stale_pins {
                println!("{stale}");
            }
            for err in &report.lint_errors {
                eprintln!("lint: {err}");
            }
            if report.has_problems() {
                return Ok(Exit::Found);
            }
            println!("All checks passed");
        }
        TreeCommand::Lint { tree } => {
            let ctx = tree.load(None)?;
            let errors = lint_tree(&ctx)?;
            for err in &errors {
                eprintln!("lint: {err}");
            }
            if !errors.is_empty() {
                return Ok(Exit::Found);
            }
        }
        TreeCommand::Bump { tree, recipes } => {
            let ctx = tree.load(None)?;
            for target in &recipes {
                let version = bump_recipe(&ctx, target)?;
                println!("{version}");
            }
        }
        TreeCommand::UpdatePins { tree, paths } => {
            let ctx = tree.load(None)?;
            update_pins(&ctx, &paths)?;
        }
        TreeCommand::Try { tree, recipe } => {
            let ctx = tree.load(None)?;
            try_build(&ctx, &recipe)?;
        }
        TreeCommand::Build {
            tree,
            key,
            jobs,
            build_jobs,
            keep_going,
            check_reproducible,
            recipes,
        } => {
            let ctx = tree.load(key)?;
            let report = build_tree(
                &ctx,
                &TreeBuildOptions {
                    keep_going,
                    check_reproducible,
                    jobs,
                    build_jobs,
                    targets: recipes,
                },
            )?;
            let track_suffix = ctx
                .track
                .as_deref()
                .map(|t| format!(" ({t})"))
                .unwrap_or_default();
            println!("\n{}{track_suffix}", ctx.config.publisher);
            print_summary("published:", &report.published);
            print_summary("up-to-date:", &report.up_to_date);
            print_summary("skipped:", &report.skipped);
            print_summary("failed:", &report.failed);
            if let Some(catalog) = &report.catalog {
                println!(
                    "repository  {} ({} catalog {catalog})",
                    ctx.repo_dir().display(),
                    ctx.config.publisher
                );
            }
            if !report.failed.is_empty() {
                return Ok(Exit::Error);
            }
        }
        TreeCommand::MintTrack { tree, key, name } => {
            let ctx = tree.load(key)?;
            mint_track(&ctx, &name)?;
        }
        TreeCommand::Resign {
            tree,
            key,
            source_repo,
        } => {
            let ctx = tree.load(key)?;
            resign_track(&ctx, source_repo.as_deref())?;
        }
        TreeCommand::Image {
            tree,
            root,
            packages,
        } => {
            let ctx = tree.load(None)?;
            build_image(&ctx, root.as_deref(), &packages)?;
        }
    }
    Ok(Exit::Ok)
}

fn print_summary(label: &str, items: &[String]) {
    if !items.is_empty() {
        println!("{label:<11} {}", items.join(" "));
    }
}

fn parse_jobs(raw: &str) -> std::result::Result<usize, String> {
    let n: usize = raw.parse().map_err(|_| {
        format!("invalid job count {raw:?}: expected an integer between 1 and 1024")
    })?;
    if !(1..=1024).contains(&n) {
        return Err(format!("job count must be between 1 and 1024, got {n}"));
    }
    Ok(n)
}

fn parse_build_jobs(raw: &str) -> std::result::Result<u32, String> {
    parse_jobs(raw).map(|n| n as u32)
}
