use super::{
    Exit,
    args::{Target, env_path, or_env},
    change::{PlanArgs, change},
    output::print_json,
};
use crate::build::sources::{SourceInput, cache_sources};
use crate::model::Version;
use crate::rebuild::{Rebuild, Verdict};
use crate::system::System;
use crate::{
    BuildSettings, BuildToolchain, GitSnapshotRef, Request, SourceLayout, fetch_build_sources,
    fetch_toolchain, generate_manifest_for_architecture, pinned_publisher,
    prepare_git_snapshot_ref, read_worker_config, suggest_dependencies,
};
use anyhow::{Context, Result, ensure};
use clap::{Args, Subcommand};
use std::os::unix::process::ExitStatusExt;
use std::{
    cmp::Ordering,
    ffi::OsString,
    io::Write,
    path::{Path, PathBuf},
};

const REBUILD_EXAMPLES: &str = "\
Examples:
  cps rebuild apps/htop                    Check that the installed package matches its recipe
  cps rebuild -o rebuilt apps/htop         Also keep the build, to inspect a difference
  cps rebuild --edit --install apps/htop   Edit the recipe, then build and install the result

The edited recipe stays in /var/lib/cps/rebuild, or ~/.local/share/cps/rebuild without root.
Sources and toolchains are cached in /var/cache/cps/rebuild, or ~/.cache/cps/rebuild.";

#[derive(Subcommand)]
pub(super) enum BuildCommand {
    /// Prepare pinned package sources for offline builds
    Source {
        #[command(subcommand)]
        command: SourceCommand,
    },
    /// Maintain build recipes and plan builds
    Recipe {
        #[command(subcommand)]
        command: RecipeCommand,
    },
    /// Prepare a package manifest for review
    Manifest {
        #[command(subcommand)]
        command: ManifestCommand,
    },
    /// Build a package with verified inputs in an offline sandbox
    Build {
        #[command(flatten)]
        inputs: BuildInputs,
        /// New directory for the build bundle: recipe, templates, manifests, and proto tree
        #[arg(short, long)]
        output: PathBuf,
        /// Build twice in fresh sandboxes and require identical outputs
        #[arg(long)]
        check_reproducible: bool,
        /// Sign a build attestation with this key: PATH, file:PATH, or command:DESCRIPTOR
        #[arg(long, value_name = "KEY")]
        key: Option<PathBuf>,
        /// Build recipe to run
        recipe: PathBuf,
    },
    /// Rebuild a published package to check it, or build and install an edited version
    #[command(after_help = REBUILD_EXAMPLES)]
    Rebuild {
        #[command(flatten)]
        target: Target,
        /// Edit the package's recipe, then build it with current toolchains
        #[arg(long)]
        edit: bool,
        /// Publish the edited build on this machine and install it
        #[arg(long, requires = "edit", conflicts_with = "root")]
        install: bool,
        /// Confirm the displayed transaction without prompting
        #[arg(short = 'y', long, requires = "install")]
        yes: bool,
        /// Copy the build bundle to this new directory
        #[arg(short, long, value_name = "DIR")]
        output: Option<PathBuf>,
        /// Package to rebuild, optionally with a publisher and version
        package: String,
    },
    /// Restore debug information for static archives and relocatable objects
    Debug {
        #[command(subcommand)]
        command: DebugCommand,
    },
    /// Run a shell or command with a recipe's verified toolchain and sources
    Develop {
        #[command(flatten)]
        inputs: BuildInputs,
        /// Host directory to mount read-write at /build/workspace
        #[arg(long)]
        workspace: Option<PathBuf>,
        recipe: PathBuf,
        /// Run this command instead of starting an interactive shell
        #[arg(last = true, value_name = "COMMAND")]
        command: Vec<OsString>,
    },
}

pub(super) fn run(command: BuildCommand) -> Result<Exit> {
    match command {
        BuildCommand::Source { command } => run_source(command)?,
        BuildCommand::Recipe { command } => return run_recipe(command),
        BuildCommand::Manifest { command } => return run_manifest(command),
        BuildCommand::Build {
            mut inputs,
            output,
            check_reproducible,
            key,
            recipe,
        } => {
            let inputs = inputs.prepare()?;
            let ids = crate::build::build(
                &recipe,
                inputs.toolchain,
                BuildSettings {
                    sources: inputs.sources.0,
                    output: &output,
                    check_reproducible,
                    builder_signing_key: key.as_deref(),
                },
                inputs.sources.1,
                &inputs.worker,
            )?;
            for id in ids {
                println!("Built {id} at {}", output.display());
            }
        }
        BuildCommand::Rebuild {
            target,
            edit,
            install,
            yes,
            output,
            package,
        } => return run_rebuild(target, edit, install, yes, output.as_deref(), &package),
        BuildCommand::Debug { command } => match command {
            DebugCommand::Restore {
                input,
                symbols,
                output,
                max_size,
            } => {
                crate::restore_debug(&input, &symbols, &output, max_size)?;
                println!("Restored {}", output.display());
            }
        },
        BuildCommand::Develop {
            mut inputs,
            workspace,
            recipe,
            command,
        } => {
            let inputs = inputs.prepare()?;
            let status = crate::develop(
                &recipe,
                inputs.toolchain,
                inputs.sources,
                workspace.as_deref(),
                &command,
                &inputs.worker,
            )?;
            let code = status
                .code()
                .unwrap_or_else(|| 128 + status.signal().unwrap_or(1));
            return Ok(Exit::Child(code as u8));
        }
    }
    Ok(Exit::Ok)
}

fn run_rebuild(
    target: Target,
    edit: bool,
    install: bool,
    yes: bool,
    output: Option<&Path>,
    package: &str,
) -> Result<Exit> {
    ensure!(
        target.root.is_some() || rustix::process::geteuid().is_root(),
        "run cps rebuild as root; it builds as the unprivileged cps-build account"
    );
    let root = target.root.clone().unwrap_or_else(|| "/".into());
    // Check what is installed, but start edits from the newest version.
    let rebuild = Rebuild::new(&root, package, !edit)?;
    if !edit {
        return Ok(match rebuild.verify(output)? {
            Verdict::Match { payloads } => {
                println!(
                    "{} matches: {payloads} files rebuilt identically",
                    rebuild.id()
                );
                Exit::Ok
            }
            Verdict::Differs(error) => {
                println!("{} differs: {error:#}", rebuild.id());
                Exit::Found
            }
        });
    }
    rebuild.edit()?;
    if !install {
        for id in rebuild.build_edited(None, output)? {
            println!("Built {id}");
        }
        return Ok(Exit::Ok);
    }
    let system = System::load(&target.config)?;
    let store = system.local_store()?;
    let built = rebuild.build_edited(Some(&store), output)?;
    let packages = rebuild.to_install(built)?;
    system.add_local_store(&system.lock()?, &store)?;
    change(
        PlanArgs::new(target, yes).into(),
        Request::Install { packages },
    )?;
    Ok(Exit::Ok)
}

#[derive(Subcommand)]
pub(super) enum DebugCommand {
    /// Recreate an unstripped file from its stripped file and CPS debug delta
    Restore {
        /// Installed stripped object or archive
        input: PathBuf,
        /// Matching .cps-debug file from the debug.symbols facet
        #[arg(long)]
        symbols: PathBuf,
        /// New path for the restored object or archive (must not exist)
        #[arg(short, long)]
        output: PathBuf,
        /// Refuse to write a restored file larger than this many bytes
        #[arg(long, value_name = "BYTES", default_value_t = crate::debug::RESTORE_LIMIT)]
        max_size: u64,
    },
}

#[derive(Args)]
pub(super) struct BuildInputs {
    /// Local repository of the toolchain publisher
    #[arg(long, requires = "trust_root")]
    repo: Option<PathBuf>,
    /// Trust root file that matches the recipe's key-sha256 pin and names the publisher
    #[arg(long, requires = "repo")]
    trust_root: Option<PathBuf>,
    /// Worker-local repository and trust root locations for the pinned publishers
    /// [default: $CPS_TOOLCHAIN_CONFIG unless --repo is given]
    #[arg(long, conflicts_with_all = ["repo", "trust_root"])]
    toolchain_config: Option<PathBuf>,
    /// Directory of the recipe's source inputs at their recipe paths
    #[arg(long)]
    sources: Option<PathBuf>,
    /// Source cache filled by cps source fetch or cps source import
    /// [default: $CPS_SOURCE_CACHE unless --sources is given]
    #[arg(long, conflicts_with = "sources")]
    source_cache: Option<PathBuf>,
    /// Build worker settings: jobs and the default toolchain environment
    /// [default: $CPS_WORKER_CONFIG]
    #[arg(long)]
    worker_config: Option<PathBuf>,
    /// Directory that keeps toolchain trees between builds, which makes builds
    /// start and finish faster; only the build user may be able to write to it
    /// [default: $CPS_TOOLCHAIN_CACHE, or no cache]
    #[arg(long)]
    toolchain_cache: Option<PathBuf>,
    /// The toolchain publisher, read from --trust-root
    #[arg(skip)]
    publisher: String,
}

struct PreparedBuildInputs<'a> {
    sources: (&'a Path, SourceLayout),
    toolchain: BuildToolchain<'a>,
    worker: crate::BuildWorker,
}

impl BuildInputs {
    fn prepare(&mut self) -> Result<PreparedBuildInputs<'_>> {
        let from_env = env_path;
        if self.repo.is_none() && self.toolchain_config.is_none() {
            self.toolchain_config = from_env("CPS_TOOLCHAIN_CONFIG");
        }
        if self.sources.is_none() && self.source_cache.is_none() {
            self.source_cache = from_env("CPS_SOURCE_CACHE");
        }
        if self.worker_config.is_none() {
            self.worker_config = from_env("CPS_WORKER_CONFIG");
        }
        if self.toolchain_cache.is_none() {
            self.toolchain_cache = from_env("CPS_TOOLCHAIN_CACHE");
        }
        ensure!(
            self.toolchain_config.is_some() || self.repo.is_some(),
            "select the toolchain with --toolchain-config or CPS_TOOLCHAIN_CONFIG, or with \
             --repo and --trust-root"
        );
        ensure!(
            self.sources.is_some() || self.source_cache.is_some(),
            "select the build sources with --sources, --source-cache, or CPS_SOURCE_CACHE"
        );
        if let Some(trust_root) = &self.trust_root {
            self.publisher = pinned_publisher(trust_root)?;
        }
        let input = self
            .source_cache
            .as_deref()
            .or(self.sources.as_deref())
            .context("missing build sources")?;
        let layout = if self.source_cache.is_some() {
            SourceLayout::Cache
        } else {
            SourceLayout::Directory
        };
        let mut worker = self
            .worker_config
            .as_deref()
            .map(read_worker_config)
            .transpose()?
            .unwrap_or_default();
        worker.toolchain_cache = self.toolchain_cache.take();
        let toolchain = if let Some(config) = self.toolchain_config.as_deref() {
            BuildToolchain::Config(config)
        } else {
            BuildToolchain::Single {
                repo: self
                    .repo
                    .as_deref()
                    .context("missing toolchain repository")?,
                publisher: &self.publisher,
                trust_key: self
                    .trust_root
                    .as_deref()
                    .context("missing toolchain trust root")?,
            }
        };
        Ok(PreparedBuildInputs {
            sources: (input, layout),
            toolchain,
            worker,
        })
    }
}

#[derive(Subcommand)]
pub(super) enum SourceCommand {
    /// Pin a Git branch, tag, or commit and prepare a versioned build recipe
    #[command(group(clap::ArgGroup::new("git_ref").required(true).args(["branch", "tag", "commit"])))]
    GitSnapshot {
        /// Local Git repository path or remote Git URL
        #[arg(long)]
        git: OsString,
        /// Branch name in the Git repository
        #[arg(long)]
        branch: Option<String>,
        /// Tag name in the Git repository
        #[arg(long)]
        tag: Option<String>,
        /// Full SHA-1 or SHA-256 commit ID
        #[arg(long)]
        commit: Option<String>,
        /// Local CPS repository used to allocate snapshot versions
        #[arg(long)]
        repo: PathBuf,
        /// The publisher's trust root JSON file that verifies the repository's catalogs
        #[arg(long)]
        trust_root: PathBuf,
        /// New directory for the pinned recipe, manifest, and archive
        #[arg(short, long)]
        output: PathBuf,
        /// Build recipe template with a pinned package manifest
        recipe: PathBuf,
    },
    /// Download missing sources over HTTPS and verify their pins
    Fetch {
        /// Source cache [default: $CPS_SOURCE_CACHE]
        #[arg(long)]
        cache: Option<PathBuf>,
        /// Prefer files from this directory before using recipe URLs
        #[arg(long)]
        from: Option<PathBuf>,
        recipe: PathBuf,
    },
    /// Verify and cache sources from a local directory
    Import {
        /// Source cache [default: $CPS_SOURCE_CACHE]
        #[arg(long)]
        cache: Option<PathBuf>,
        #[arg(long)]
        from: PathBuf,
        recipe: PathBuf,
    },
    /// Fetch the sources a publisher archived for a published build
    FetchArchived {
        #[arg(long)]
        repo: PathBuf,
        /// Pinned trust root of the publisher, which also names it
        #[arg(long)]
        trust_root: PathBuf,
        /// Source cache [default: $CPS_SOURCE_CACHE]
        #[arg(long)]
        cache: Option<PathBuf>,
        /// Select a historical signed catalog by SHA-256
        #[arg(long)]
        catalog: Option<String>,
        package_id: String,
    },
}

#[derive(Subcommand)]
pub(super) enum ManifestCommand {
    /// Generate KDL from a staged prototype tree
    Generate {
        /// Staged prototype tree to describe
        #[arg(long)]
        proto: PathBuf,
        /// Publisher of the package
        #[arg(long)]
        publisher: String,
        /// Package version, such as 1.0.0-0
        #[arg(long)]
        version: String,
        /// Restrict the package to one architecture, such as x86_64
        #[arg(long)]
        arch: Option<String>,
        /// Owner of every generated action, a user name such as root
        #[arg(long, default_value = "root")]
        owner: String,
        /// Group of every generated action, a group name such as root
        #[arg(long, default_value = "root")]
        group: String,
        /// Package name, such as apps/tool
        name: String,
    },
    /// Review generated library capabilities and suggest path-based requires using pinned catalogs
    Dependencies {
        #[arg(long)]
        proto: PathBuf,
        /// Image configuration with target architecture, facets, and local publisher paths
        #[arg(long)]
        config: PathBuf,
        /// Exact signed catalog digest for each configured publisher
        #[arg(long = "catalog", required = true, value_name = "PUBLISHER=SHA256")]
        catalogs: Vec<String>,
        /// Target PATH directory for env shebangs, in search order
        #[arg(long = "path-dir", default_values = ["/usr/bin", "/bin"], value_name = "PATH")]
        path_dirs: Vec<String>,
        /// Fail when a detected external provider lacks a matching direct require
        #[arg(long)]
        check: bool,
        manifest: PathBuf,
    },
    /// Show the shared-library capabilities that publication generates
    Generated {
        #[arg(long)]
        proto: PathBuf,
        manifest: PathBuf,
    },
}

#[derive(Subcommand)]
pub(super) enum RecipeCommand {
    /// Refresh toolchain, manifest, and source pins in recipes, keeping their formatting
    #[command(group(
        clap::ArgGroup::new("pins")
            .required(true)
            .multiple(true)
            .args(["catalogs", "trust_roots", "manifests", "local_sources", "sources"])
    ))]
    Repin {
        /// New catalog digest for a toolchain publisher
        #[arg(long = "toolchain-catalog", value_name = "PUBLISHER=SHA256")]
        catalogs: Vec<String>,
        /// Set key-sha256 of the toolchain publisher that this trust root names
        #[arg(long = "trust-root", value_name = "PATH")]
        trust_roots: Vec<PathBuf>,
        /// Recompute manifest digests from the templates next to each recipe
        #[arg(long)]
        manifests: bool,
        /// Recompute source sizes and digests from files in each recipe's directory
        #[arg(long)]
        local_sources: bool,
        /// Recompute source sizes and digests from this directory laid out by source path (repeatable, searched in order)
        #[arg(long, value_name = "DIR")]
        sources: Vec<PathBuf>,
        /// Print the changes without writing them
        #[arg(short = 'n', long, conflicts_with = "check")]
        dry_run: bool,
        /// Write nothing, print stale pins, and fail if any pin is stale
        #[arg(long)]
        check: bool,
        /// Recipe files or directories to search for recipes
        #[arg(required = true, value_name = "PATH")]
        paths: Vec<PathBuf>,
    },
    /// Print recipes in dependency order for building
    Order {
        /// Show the recipes that each recipe follows and why
        #[arg(long)]
        explain: bool,
        /// Print JSON instead of text, with each recipe's packages and predecessors
        #[arg(long, conflicts_with = "explain")]
        json: bool,
        /// Recipe files or directories to search for recipes
        #[arg(required = true, value_name = "PATH")]
        paths: Vec<PathBuf>,
    },
    /// Print each recipe's version, packages, and sources
    Show {
        /// Print JSON instead of text, with source pins and package links
        #[arg(long)]
        json: bool,
        /// Recipe files or directories to search for recipes
        #[arg(required = true, value_name = "PATH")]
        paths: Vec<PathBuf>,
    },
    /// Print <, =, or > for the order in which upgrades take two versions
    CompareVersions { left: Version, right: Version },
    /// List the packages and recipes to rebuild after packages change
    Rebuilds {
        /// Image configuration with target architecture and local publisher paths
        #[arg(long)]
        config: PathBuf,
        /// Exact signed catalog digest for each configured publisher
        #[arg(long = "catalog", required = true, value_name = "PUBLISHER=SHA256")]
        catalogs: Vec<String>,
        /// Changed package, compared with its previous version
        #[arg(long = "changed", required = true, value_name = "PACKAGE[@VERSION]")]
        changed: Vec<String>,
        /// Recipe files or directories that produce the packages
        #[arg(long = "recipes", value_name = "PATH")]
        recipes: Vec<PathBuf>,
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
    },
    /// Fetch payloads for the toolchain pinned by a build recipe
    FetchToolchain {
        /// Toolchain configuration [default: $CPS_TOOLCHAIN_CONFIG]
        #[arg(long)]
        toolchain_config: Option<PathBuf>,
        /// Worker configuration whose default environment the build adds
        /// [default: $CPS_WORKER_CONFIG]
        #[arg(long)]
        worker_config: Option<PathBuf>,
        recipe: PathBuf,
    },
}

fn run_source(command: SourceCommand) -> Result<()> {
    match command {
        SourceCommand::GitSnapshot {
            git,
            branch,
            tag,
            commit,
            repo,
            trust_root,
            output,
            recipe,
        } => {
            let source = match (branch.as_deref(), tag.as_deref(), commit.as_deref()) {
                (Some(branch), None, None) => GitSnapshotRef::Branch(branch),
                (None, Some(tag), None) => GitSnapshotRef::Tag(tag),
                (None, None, Some(commit)) => GitSnapshotRef::Commit(commit),
                _ => unreachable!("clap requires exactly one Git selector"),
            };
            let (package, commit) =
                prepare_git_snapshot_ref(&recipe, &git, source, &repo, &trust_root, &output)?;
            println!("Prepared {package} from {}", source.provenance(&commit));
        }
        SourceCommand::Fetch {
            cache,
            from,
            recipe,
        } => {
            let cache = or_env(cache, "--cache", "CPS_SOURCE_CACHE")?;
            let count = cache_sources(
                &recipe,
                &cache,
                SourceInput::Fetch {
                    local: from.as_deref(),
                },
            )?;
            println!("Verified {count} pinned source(s) in the cache");
        }
        SourceCommand::Import {
            cache,
            from,
            recipe,
        } => {
            let cache = or_env(cache, "--cache", "CPS_SOURCE_CACHE")?;
            let count = cache_sources(&recipe, &cache, SourceInput::Import(&from))?;
            println!("Verified {count} pinned source(s) in the cache");
        }
        SourceCommand::FetchArchived {
            repo,
            trust_root,
            cache,
            catalog,
            package_id,
        } => {
            let cache = or_env(cache, "--cache", "CPS_SOURCE_CACHE")?;
            let count = fetch_build_sources(
                &repo,
                &pinned_publisher(&trust_root)?,
                &trust_root,
                &package_id,
                catalog.as_deref(),
                &cache,
            )?;
            println!("Verified {count} archived source object(s) for {package_id}");
        }
    }
    Ok(())
}

fn run_manifest(command: ManifestCommand) -> Result<Exit> {
    match command {
        ManifestCommand::Generate {
            proto,
            publisher,
            version,
            arch,
            owner,
            group,
            name,
        } => {
            let text = generate_manifest_for_architecture(
                &proto,
                &publisher,
                &name,
                &version,
                &owner,
                &group,
                arch.as_deref(),
            )?;
            std::io::stdout().lock().write_all(text.as_bytes())?;
        }
        ManifestCommand::Dependencies {
            proto,
            config,
            catalogs,
            path_dirs,
            check,
            manifest,
        } => {
            let inspect = if check {
                crate::check_manifest_dependencies
            } else {
                suggest_dependencies
            };
            let (suggestions, diagnostics) =
                inspect(&proto, &manifest, &config, &catalogs, &path_dirs)?;
            std::io::stdout().lock().write_all(suggestions.as_bytes())?;
            if !diagnostics.is_empty() {
                for diagnostic in diagnostics {
                    eprintln!("cps: {diagnostic}");
                }
                return Ok(Exit::Found);
            }
        }
        ManifestCommand::Generated { proto, manifest } => {
            let text = crate::generated_dependencies(&proto, &manifest)?;
            std::io::stdout().lock().write_all(text.as_bytes())?;
        }
    }
    Ok(Exit::Ok)
}

fn run_recipe(command: RecipeCommand) -> Result<Exit> {
    match command {
        RecipeCommand::Order {
            explain,
            json,
            paths,
        } => {
            let order = crate::orchestrate::build_order(&paths)?;
            for warning in &order.warnings {
                eprintln!("cps: {warning}");
            }
            if json {
                print_json(&order.recipes)?;
                return Ok(Exit::Ok);
            }
            for queued in order.recipes {
                println!("{}", queued.recipe.display());
                if explain {
                    println!("    builds {}", queued.packages.join(", "));
                    for (recipe, reason) in queued.after {
                        println!("    after {}: {reason}", recipe.display());
                    }
                }
            }
        }
        RecipeCommand::Show { json, paths } => {
            let recipes = crate::orchestrate::describe_recipes(&paths)?;
            if json {
                print_json(&recipes)?;
                return Ok(Exit::Ok);
            }
            for recipe in recipes {
                println!("{}", recipe.recipe.display());
                for package in recipe.packages {
                    println!("    builds {} {}", package.name, package.version);
                }
                for source in recipe.sources {
                    println!("    source {}", source.name);
                }
            }
        }
        RecipeCommand::CompareVersions { left, right } => {
            println!(
                "{}",
                match left.semantic().cmp(&right.semantic()) {
                    Ordering::Less => '<',
                    Ordering::Equal => '=',
                    Ordering::Greater => '>',
                }
            );
        }
        RecipeCommand::Rebuilds {
            config,
            catalogs,
            changed,
            recipes,
            json,
        } => {
            let plan = crate::orchestrate::rebuild_plan(&config, &catalogs, &changed, &recipes)?;
            for warning in &plan.warnings {
                eprintln!("cps: {warning}");
            }
            if json {
                print_json(&plan)?;
                return Ok(Exit::Ok);
            }
            for change in plan.changed {
                match change.previous {
                    Some(previous) => println!("changed {} from {previous}", change.id),
                    None => println!("changed {}", change.id),
                }
                for name in change.removed {
                    println!("    removes {name}");
                }
                for name in change.added {
                    println!("    adds {name}");
                }
            }
            for rebuild in plan.rebuilds {
                let kind = if rebuild.breaks { "breaks" } else { "rebuild" };
                println!("{kind} {}", rebuild.id);
                for reason in rebuild.reasons {
                    println!("    {reason}");
                }
                if let Some(recipe) = rebuild.recipe {
                    println!("    recipe {}", recipe.display());
                }
            }
            for recipe in plan.recipes {
                println!("recipe {}", recipe.display());
            }
        }
        RecipeCommand::FetchToolchain {
            toolchain_config,
            worker_config,
            recipe,
        } => {
            let toolchain_config = or_env(
                toolchain_config,
                "--toolchain-config",
                "CPS_TOOLCHAIN_CONFIG",
            )?;
            let worker = worker_config
                .or_else(|| env_path("CPS_WORKER_CONFIG"))
                .as_deref()
                .map(read_worker_config)
                .transpose()?
                .unwrap_or_default();
            let count = fetch_toolchain(&recipe, &toolchain_config, &worker)?;
            println!("Verified {count} toolchain payload(s)");
        }
        RecipeCommand::Repin {
            catalogs,
            trust_roots,
            manifests,
            local_sources,
            sources,
            dry_run,
            check,
            paths,
        } => {
            let request = crate::orchestrate::RepinRequest {
                catalogs,
                trust_roots,
                manifests,
                local_sources,
                sources,
            };
            let report = crate::orchestrate::repin_recipes(&paths, &request, !(dry_run || check))?;
            for warning in &report.warnings {
                eprintln!("cps: {warning}");
            }
            let verb = if check {
                "stale"
            } else if dry_run {
                "would repin"
            } else {
                "repinned"
            };
            let mut stale = 0;
            for recipe in &report.recipes {
                for change in &recipe.changes {
                    stale += 1;
                    println!(
                        "{verb} {} {} {} -> {}",
                        recipe.recipe.display(),
                        change.pin,
                        change.from,
                        change.to
                    );
                }
                if let Some(hash) = &recipe.recipe_sha256
                    && !check
                {
                    println!("recipe {} sha256 {hash}", recipe.recipe.display());
                }
            }
            if check && stale > 0 {
                eprintln!(
                    "cps: {stale} pin(s) in {} recipe(s) are stale; run cps recipe repin without --check to update them",
                    report.recipes.len()
                );
                return Ok(Exit::Found);
            }
        }
    }
    Ok(Exit::Ok)
}
