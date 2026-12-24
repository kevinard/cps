pub(crate) mod expand;
pub(crate) mod pattern;
pub(crate) mod sandbox;
pub(crate) mod snapshot;
pub(crate) mod sources;
mod staged;
mod strip;
pub(crate) use snapshot::{GitSnapshotRef, prepare_git_snapshot_ref};

use staged::StagedTree;

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, Write},
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::ExitStatus,
};

use anyhow::{Context, Result, bail, ensure};
use rustix::{
    fs::{AtFlags, CWD, RenameFlags, Timespec, Timestamps, renameat_with, utimensat},
    process::geteuid,
};
use tempfile::TempDir;

use crate::{
    attestation::{self, BuildRuns, BuildTrust, PinnedPackage, Toolchain},
    image::{Installed, Managed, root::Root},
    kdl_format::{
        PublisherConfig,
        build::{
            BuildRecipe, PublisherPin, Template, TemplatePin, parse_template, read_effective,
            read_toolchain_config,
        },
        manifest_text,
    },
    model::{FileDigest, Manifest, Node, digest, digest_reader},
    plan::{CandidateSet, Candidates, resolve_packages, select_paths},
    repo::{
        MANIFEST_LIMIT, SigningKey, read_limited, read_trust_root,
        release::{compressed_payload_name, copy_compressed_payload, fetch_repository_payloads},
        snapshot, stage_blob,
    },
};

const MOUNTS: &[&str] = &[
    "build", "dev", "out", "proc", "recipe", "run", "sources", "tmp",
];

pub(crate) struct BuildSettings<'a> {
    pub sources: &'a Path,
    pub output: &'a Path,
    pub check_reproducible: bool,
    pub builder_signing_key: Option<&'a Path>,
    /// Keep the build tree in this new directory for later [`develop`] sessions.
    pub keep_tree: Option<&'a Path>,
}

/// What a [`develop`] session runs, and the directories it starts from.
pub(crate) struct DevelopSession<'a> {
    /// A host directory mounted at `/build/workspace`.
    pub workspace: Option<&'a Path>,
    /// A tree that a build of this exact recipe kept.
    pub restore_tree: Option<&'a Path>,
    /// The command to run, or an interactive shell when empty.
    pub command: &'a [OsString],
}

/// The build tree of a running build, moved into place once its bundle is
/// published and removed if the build fails. In it, `build` is the sandbox's
/// `/build` as the recipe script left it, and `build.kdl` is the effective
/// recipe, whose toolchain and source pins say what the tree was built from.
struct KeptTree<'a> {
    stage: sandbox::WorkTree,
    destination: &'a Path,
}

const TREE_BUILD: &str = "build";
const TREE_RECIPE: &str = "build.kdl";

impl<'a> KeptTree<'a> {
    /// Check DESTINATION before the build, so that a long one does not fail
    /// at its end.
    fn new(destination: &'a Path, work: &Path) -> Result<Self> {
        match destination.symlink_metadata() {
            Ok(_) => bail!("build tree {} already exists", destination.display()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        let stage = sandbox::WorkTree::new_in(parent(destination), ".cps-tree-")
            .with_context(|| format!("opening the parent of {}", destination.display()))?;
        ensure!(
            fs::metadata(stage.path())?.dev() == fs::metadata(work)?.dev(),
            "the build tree {} must be on the filesystem of TMPDIR",
            destination.display()
        );
        Ok(Self { stage, destination })
    }

    fn build(&self) -> PathBuf {
        self.stage.path().join(TREE_BUILD)
    }

    fn finish(self, recipe_bytes: &[u8]) -> Result<()> {
        fs::write(self.stage.path().join(TREE_RECIPE), recipe_bytes)?;
        renameat_with(
            CWD,
            self.stage.path(),
            CWD,
            self.destination,
            RenameFlags::NOREPLACE,
        )
        .with_context(|| format!("creating {}", self.destination.display()))
    }
}

pub(crate) enum BuildToolchain<'a> {
    Single {
        repo: &'a Path,
        publisher: &'a str,
        trust_key: &'a Path,
    },
    Config(&'a Path),
}

/// Worker settings that are not part of a recipe. Sizing the builder is the
/// host's job: CPS imposes no time, memory, or disk limits. Run it under a
/// systemd unit or `timeout` to bound a build, and point `TMPDIR` at the
/// filesystem, disk or tmpfs, that holds its scratch space.
#[derive(Default)]
pub(crate) struct BuildWorker {
    /// Parallel jobs for the build script; by default the usable CPUs.
    pub(crate) jobs: Option<u32>,
    /// The toolchain environment package added to every recipe that names
    /// none. It becomes part of the effective recipe.
    pub(crate) environment: Option<String>,
}

impl BuildWorker {
    /// The job count exported as `CPS_BUILD_JOBS` and `MAKEFLAGS`. Without a
    /// configured count, CPS uses the CPUs available to this process, which
    /// accounts for affinity and the cgroup CPU quota.
    pub(crate) fn jobs(&self) -> u32 {
        self.jobs.unwrap_or_else(|| {
            let cpus = std::thread::available_parallelism().map_or(1, |count| count.get());
            u32::try_from(cpus.clamp(1, 1024)).unwrap_or(1)
        })
    }
}

/// A different job count for the repeated build, so that output that depends on
/// parallelism fails the reproducibility check.
fn check_jobs(jobs: u32) -> u32 {
    if jobs > 1 { jobs.div_ceil(2) } else { 2 }
}

#[derive(Clone, Copy)]
pub(crate) enum SourceLayout {
    Directory,
    Cache,
}

/// Build a recipe with its pinned toolchain, overriding named recipe options and
/// recording their effective values in the bundle. Returns the IDs of the
/// packages that the build produced.
pub(crate) fn build(
    recipe_path: &Path,
    location: BuildToolchain<'_>,
    settings: BuildSettings<'_>,
    layout: SourceLayout,
    worker: &BuildWorker,
    overrides: &BTreeMap<String, String>,
) -> Result<Vec<String>> {
    let BuildSettings {
        sources,
        output,
        check_reproducible,
        builder_signing_key,
        keep_tree,
    } = settings;
    let (recipe_bytes, recipe, templates) = checked_recipe(recipe_path, worker, overrides)?;

    let destination = fs::canonicalize(parent(output))
        .with_context(|| format!("opening the parent of {}", output.display()))?;
    let name = output.file_name().context("missing build output name")?;
    match destination.join(name).symlink_metadata() {
        Ok(_) => bail!("build output already exists"),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    // The work directory holds the toolchain, the outputs and each run's
    // scratch space.
    let work = sandbox::WorkTree::new()?;
    let kept = keep_tree
        .map(|tree| KeptTree::new(tree, work.path()))
        .transpose()?;
    let resolved_toolchain = prepare_workspace(work.path(), sources, location, &recipe, layout)?;
    let parsed: Vec<_> = templates
        .iter()
        .map(|input| input.template.clone())
        .collect();

    let stage = TempDir::new_in(&destination)?;
    let proto = stage.path().join("proto");
    fs::create_dir(&proto).with_context(|| format!("creating {}", proto.display()))?;
    let jobs = worker.jobs();
    let kept_build = kept.as_ref().map(KeptTree::build);
    let built = run(
        work.path(),
        &recipe,
        &parsed,
        jobs,
        Some(&proto),
        kept_build.as_deref(),
    )?;
    if check_reproducible {
        let repeated = run(work.path(), &recipe, &parsed, check_jobs(jobs), None, None)?;
        for (path, hash) in &built.artifacts {
            ensure!(
                repeated.artifacts.get(path) == Some(hash),
                "build is not reproducible for {path}"
            );
        }
        ensure!(
            repeated.artifacts.len() == built.artifacts.len(),
            "build is not reproducible: the repeated build shipped different files"
        );
        for (first, second) in built.manifests.iter().zip(&repeated.manifests) {
            ensure!(
                first == second,
                "build is not reproducible: the expanded manifest for {} differs",
                first.name
            );
        }
    }
    let mut tree = StagedTree::open(stage.path(), recipe.epoch)?;
    let mut write = |path: &str, bytes: &[u8]| -> Result<()> {
        let mut file = tree.create(path)?;
        file.write_all(bytes)
            .with_context(|| format!("writing build bundle file {path}"))?;
        tree.normalize_file(&file, 0o644)
    };
    write("build.kdl", &recipe_bytes)?;
    for input in &templates {
        write(&format!("{TEMPLATES}/{}", input.path), &input.bytes)?;
    }
    for manifest in &built.manifests {
        let text = manifest_text(manifest);
        ensure!(
            text.len() as u64 <= MANIFEST_LIMIT,
            "expanded manifest for {} exceeds {MANIFEST_LIMIT} bytes",
            manifest.name
        );
        write(&expanded_manifest_path(&manifest.name), text.as_bytes())?;
    }
    if let Some(key) = builder_signing_key {
        let runs = if check_reproducible {
            BuildRuns::Reproducible
        } else {
            BuildRuns::Single
        };
        let bytes = attestation::sign(
            &SigningKey::open(key)?,
            attestation::BuildStatement {
                manifests: &built.manifests,
                recipe: &recipe,
                recipe_bytes: &recipe_bytes,
                toolchain: resolved_toolchain,
                artifacts: &built.artifacts,
                proto: &Root::open(&proto)?,
                runs,
            },
        )?;
        write("attestation.json", &bytes)?;
    }
    tree.finish()?;
    publish_bundle(&stage, &destination, name)?;
    if let Some(kept) = kept {
        kept.finish(&recipe_bytes)?;
    }
    Ok(built.manifests.iter().map(Manifest::id).collect())
}

/// Move a complete staged bundle to `destination/name`, which must not exist.
/// The bundle is flushed first, so the name never refers to a partial bundle.
pub(crate) fn publish_bundle(
    stage: &TempDir,
    destination: &Path,
    name: &std::ffi::OsStr,
) -> Result<()> {
    Root::open(stage.path())?.sync()?;
    let parent = File::open(destination)?;
    renameat_with(
        &parent,
        stage.path().file_name().context("missing staging name")?,
        &parent,
        name,
        RenameFlags::NOREPLACE,
    )
    .with_context(|| format!("creating {}", destination.join(name).display()))?;
    parent.sync_all()?;
    Ok(())
}

/// The bundle directory that holds the recipe's pinned templates at their recipe paths.
pub(crate) const TEMPLATES: &str = "templates";

/// The bundle path of the expanded manifest for one output package.
pub(crate) fn expanded_manifest_path(name: &str) -> String {
    format!("manifests/{name}.kdl")
}

/// Read one output's expanded manifest from a bundle without following
/// symlinks, and check that its template produces it.
pub(crate) fn read_expanded_output(
    bundle: &Root,
    recipe: &BuildRecipe,
    template: &Template,
) -> Result<Manifest> {
    let name = &template.manifest.name;
    let bytes = read_limited(bundle.file(&expanded_manifest_path(name))?, MANIFEST_LIMIT)
        .with_context(|| format!("reading the expanded manifest for {name}"))?;
    let manifest = crate::kdl_format::parse_manifest(std::str::from_utf8(&bytes)?)?;
    manifest.validate(false)?;
    manifest.check_architecture(&recipe.arch)?;
    expand::check_expansion(template, &manifest, recipe.strip)?;
    Ok(manifest)
}

/// Write explicit manifests into a test bundle as both the pinned templates and
/// their expansions.
#[cfg(test)]
pub(crate) fn write_explicit_outputs(bundle: &Path, manifests: &[(&str, &[u8])]) -> Result<()> {
    for (path, bytes) in manifests {
        let name = crate::kdl_format::parse_manifest(std::str::from_utf8(bytes)?)?.name;
        for path in [
            bundle.join(TEMPLATES).join(path),
            bundle.join(expanded_manifest_path(&name)),
        ] {
            fs::create_dir_all(parent(&path))
                .with_context(|| format!("creating the directory of {}", path.display()))?;
            fs::write(&path, bytes).with_context(|| format!("writing {}", path.display()))?;
        }
    }
    Ok(())
}

/// Run a shell or command with a recipe's verified build inputs.
pub(crate) fn develop(
    recipe_path: &Path,
    location: BuildToolchain<'_>,
    sources: (&Path, SourceLayout),
    session: DevelopSession<'_>,
    worker: &BuildWorker,
    overrides: &BTreeMap<String, String>,
) -> Result<ExitStatus> {
    let (recipe_bytes, recipe, _) = checked_recipe(recipe_path, worker, overrides)?;
    if let Some(tree) = session.restore_tree {
        let kept = fs::read(tree.join(TREE_RECIPE))
            .with_context(|| format!("reading the recipe of the build tree {}", tree.display()))?;
        ensure!(
            kept == recipe_bytes,
            "the build tree {} was kept from a different recipe, toolchain or set of options",
            tree.display()
        );
    }
    let restore = session.restore_tree.map(|tree| tree.join(TREE_BUILD));
    let workspace = session.workspace.map(fs::canonicalize).transpose()?;
    let work = sandbox::WorkTree::new()?;
    if let Some(workspace) = &workspace {
        ensure!(
            workspace.is_dir(),
            "development workspace must be a directory"
        );
        ensure!(
            !fs::canonicalize(work.path())?.starts_with(workspace),
            "choose a workspace that does not contain the sandbox staging directory"
        );
    }
    prepare_workspace(work.path(), sources.0, location, &recipe, sources.1)?;
    let output = TempDir::new_in(work.path())?;
    sandbox::run(
        work.path(),
        output.path(),
        &recipe,
        &recipe.sandbox,
        worker.jobs(),
        sandbox::Mode::Develop {
            workspace: workspace.as_deref(),
            restore: restore.as_deref(),
            command: session.command,
        },
    )
}

fn checked_recipe(
    recipe_path: &Path,
    worker: &BuildWorker,
    overrides: &BTreeMap<String, String>,
) -> Result<(Vec<u8>, BuildRecipe, Vec<TemplateInput>)> {
    ensure!(
        !geteuid().is_root(),
        "package builds require an unprivileged user"
    );
    ensure!(
        matches!(std::env::consts::ARCH, "x86_64" | "aarch64"),
        "the build sandbox supports x86_64 and aarch64"
    );
    let (recipe_bytes, recipe) =
        read_effective(recipe_path, overrides, worker.environment.as_deref())?;
    ensure!(
        recipe.arch == std::env::consts::ARCH,
        "toolchain architecture {} does not match this build worker",
        recipe.arch
    );
    let templates = read_templates(&Root::open(parent(recipe_path))?, &recipe)?;
    Ok((recipe_bytes, recipe, templates))
}

/// A pinned template with its exact bytes.
pub(crate) struct TemplateInput {
    pub path: String,
    pub bytes: Vec<u8>,
    pub template: Template,
}

/// Read and check every template that a recipe pins, relative to `directory`.
pub(crate) fn read_templates(directory: &Root, recipe: &BuildRecipe) -> Result<Vec<TemplateInput>> {
    load_templates(recipe, |pin| {
        read_limited(directory.file(&pin.path)?, MANIFEST_LIMIT)
            .with_context(|| format!("reading manifest {}", pin.path))
    })
}

/// Check the bytes of every template that a recipe pins.
pub(crate) fn load_templates(
    recipe: &BuildRecipe,
    mut read: impl FnMut(&TemplatePin) -> Result<Vec<u8>>,
) -> Result<Vec<TemplateInput>> {
    let mut names = BTreeSet::new();
    let mut publisher = None;
    recipe
        .manifests
        .iter()
        .map(|pin| {
            let bytes = read(pin)?;
            ensure!(
                digest(&bytes) == pin.sha256,
                "manifest digest mismatch for {}",
                pin.path
            );
            let template = parse_template(std::str::from_utf8(&bytes)?, recipe)
                .with_context(|| format!("reading manifest {}", pin.path))?;
            let manifest = &template.manifest;
            ensure!(
                names.insert(manifest.name.clone()),
                "the recipe builds {} twice",
                manifest.name
            );
            ensure!(
                publisher.get_or_insert_with(|| manifest.publisher.clone()) == &manifest.publisher,
                "every package of one build must belong to one publisher"
            );
            Ok(TemplateInput {
                path: pin.path.clone(),
                bytes,
                template,
            })
        })
        .collect()
}

fn prepare_workspace(
    work: &Path,
    sources: &Path,
    location: BuildToolchain<'_>,
    recipe: &BuildRecipe,
    layout: SourceLayout,
) -> Result<Toolchain> {
    let inputs = work.join("sources");
    fs::create_dir(&inputs).with_context(|| format!("creating {}", inputs.display()))?;
    stage_sources(
        sources,
        &inputs,
        recipe,
        matches!(layout, SourceLayout::Cache),
    )?;
    let script = work.join("build.sh");
    fs::write(&script, &recipe.script).with_context(|| format!("writing {}", script.display()))?;
    set_mode(&script, 0o444)?;
    normalize(&script, recipe.epoch)?;
    let toolchain = work.join("toolchain");
    fs::create_dir(&toolchain).with_context(|| format!("creating {}", toolchain.display()))?;
    prepare_toolchain(&toolchain, location, recipe)
}

fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn normalize(path: &Path, epoch: u32) -> Result<()> {
    utimensat(CWD, path, &build_times(epoch), AtFlags::SYMLINK_NOFOLLOW)?;
    Ok(())
}

fn build_times(epoch: u32) -> Timestamps {
    let time = Timespec {
        tv_sec: i64::from(epoch),
        tv_nsec: 0,
    };
    Timestamps {
        last_access: time,
        last_modification: time,
    }
}

fn set_mode(path: &Path, mode: u32) -> Result<()> {
    Ok(fs::set_permissions(path, fs::Permissions::from_mode(mode))?)
}

fn stage_sources(root: &Path, input: &Path, recipe: &BuildRecipe, cached: bool) -> Result<()> {
    let root = Root::open(root)?;
    let root = if cached {
        root.subdir(sources::OBJECTS)?
    } else {
        root
    };
    let mut tree = StagedTree::open(input, recipe.epoch)?;
    for (path, source) in &recipe.sources {
        let pin = &source.pin;
        let file = root
            .file(if cached { &pin.sha256 } else { path })
            .with_context(|| format!("opening build source {path}"))?;
        let mut destination = tree.create(path)?;
        sources::copy_verified(file, &mut destination, pin, path)?;
        tree.normalize_file(&destination, 0o444)?;
    }
    tree.finish()
}

struct ToolchainRepository {
    pin: PublisherPin,
    repository: PathBuf,
    key: Vec<u8>,
    build_trust: Option<BuildTrust>,
}

impl ToolchainRepository {
    fn configured(entry: PublisherConfig, pin: &PublisherPin) -> Result<Self> {
        let key = read_trust_root(&entry.trust_key)?;
        let key_sha256 = digest(&key);
        ensure!(
            pin.key_sha256 == key_sha256,
            "toolchain key digest mismatch for {}",
            entry.name
        );
        let build_trust = entry
            .build_trust
            .as_ref()
            .map(|config| config.load(&key))
            .transpose()
            .with_context(|| format!("loading build trust for {}", entry.name))?;
        Ok(Self {
            pin: pin.clone(),
            repository: entry.repository,
            key,
            build_trust,
        })
    }
}

fn toolchain_repositories(
    pins: &[PublisherPin],
    location: BuildToolchain<'_>,
) -> Result<Vec<ToolchainRepository>> {
    match location {
        BuildToolchain::Single {
            repo,
            publisher,
            trust_key,
        } => {
            let [pin] = pins else {
                bail!("multiple pinned publishers require a toolchain configuration");
            };
            ensure!(
                pin.name == publisher,
                "toolchain publisher differs from the recipe pin"
            );
            let key = read_trust_root(trust_key)?;
            ensure!(
                pin.key_sha256 == digest(&key),
                "toolchain key digest mismatch for {publisher}"
            );
            Ok(vec![ToolchainRepository {
                pin: pin.clone(),
                repository: repo.to_owned(),
                key,
                build_trust: None,
            }])
        }
        BuildToolchain::Config(config) => {
            let mut config = read_toolchain_config(config)
                .with_context(|| format!("loading toolchain configuration {}", config.display()))?;
            ensure!(
                pins.len() == config.len(),
                "toolchain configuration does not match the pinned publishers"
            );
            pins.iter()
                .map(|pin| {
                    let entry = config.remove(&pin.name).with_context(|| {
                        format!("missing toolchain configuration for {}", pin.name)
                    })?;
                    ToolchainRepository::configured(entry, pin)
                })
                .collect()
        }
    }
}

struct ResolvedToolchain {
    repositories: Vec<ToolchainRepository>,
    installed: BTreeMap<String, Installed>,
    paths: BTreeMap<String, Managed>,
    /// Bootstrap requests that no pinned catalog offered.
    absent: BTreeSet<String>,
}

fn resolve_toolchain(
    location: BuildToolchain<'_>,
    recipe: &BuildRecipe,
) -> Result<ResolvedToolchain> {
    let repositories = toolchain_repositories(&recipe.toolchain, location)?;
    let mut requested = recipe.requested()?;
    let mut sources: BTreeMap<_, _> = requested
        .values()
        .filter_map(|spec| {
            spec.publisher
                .map(|publisher| (spec.name.to_owned(), publisher))
        })
        .collect();
    let mut candidates = CandidateSet::default();
    let mut builds = BTreeMap::new();
    for source in &repositories {
        let pin = &source.pin;
        let release = snapshot(
            &source.repository,
            &pin.name,
            &source.key,
            Some(&pin.catalog_sha256),
        )
        .with_context(|| format!("loading pinned toolchain catalog for {}", pin.name))?;
        candidates.add_obsoletions(&mut sources, &pin.name, &release.obsoletions);
        candidates.add_packages(&mut sources, &pin.name, &recipe.arch, release.packages);
        if let Some(trust) = &source.build_trust {
            builds.insert(
                pin.name.as_str(),
                (&source.repository, trust, release.builds),
            );
        }
    }
    // A bootstrap request that no pinned catalog offers is left out, and the
    // attestation records that it was absent.
    let mut absent = BTreeSet::new();
    requested.retain(|name, _| {
        if candidates.offers(name) || !recipe.is_bootstrap(name) {
            return true;
        }
        absent.insert((*name).to_owned());
        false
    });
    let (installed, paths) = resolve_packages(
        &BTreeMap::new(),
        Candidates {
            packages: &candidates.packages,
            obsoletions: &candidates.obsoletions,
            freezes: &BTreeMap::new(),
            profile_packages: &BTreeMap::new(),
        },
        &requested,
        false,
        crate::plan::Retention::None,
        true,
        |installed| {
            select_paths(
                crate::model::Selection::arch(&recipe.arch, &BTreeMap::new()),
                &BTreeMap::new(),
                crate::model::Ownership::Named,
                installed,
            )
        },
    )
    .context("resolving build toolchain")?;
    for (name, managed) in &paths {
        let (top, _) = name.split_once('/').unwrap_or((name, ""));
        ensure!(
            !MOUNTS.contains(&top) || (name == top && managed.node.is_dir()),
            "toolchain path {name} conflicts with a sandbox mount"
        );
    }
    for package in installed.values() {
        let published = &package.published;
        if let Some((repository, trust, evidence)) =
            builds.get(published.manifest.publisher.as_str())
        {
            evidence.verify(repository, [*trust], published)?;
        }
    }
    Ok(ResolvedToolchain {
        repositories,
        installed,
        paths,
        absent,
    })
}

pub(crate) fn verify_toolchain(
    config: &Path,
    recipe: &BuildRecipe,
    claimed: &Toolchain,
) -> Result<()> {
    let selection = resolve_toolchain(BuildToolchain::Config(config), recipe)?;
    ensure!(
        &selection.evidence() == claimed,
        "attested toolchain differs from the independently resolved toolchain"
    );
    Ok(())
}

/// Verify the pinned build selection and fetch only its required toolchain
/// payloads, including the worker's default environment package.
pub(crate) fn fetch_toolchain(
    recipe_path: &Path,
    config: &Path,
    worker: &BuildWorker,
) -> Result<usize> {
    let (_, recipe) = read_effective(recipe_path, &BTreeMap::new(), worker.environment.as_deref())?;
    let selection = resolve_toolchain(BuildToolchain::Config(config), &recipe)?;
    let mut required = BTreeMap::<_, BTreeMap<_, u64>>::new();
    for managed in selection.paths.values() {
        if let Node::File { sha256, size, .. } = &managed.node {
            let publisher = selection.file_publisher(managed)?;
            let length = required
                .entry(publisher)
                .or_default()
                .entry(sha256.as_str())
                .or_insert(*size);
            ensure!(
                *length == *size,
                "conflicting toolchain payload lengths for {sha256}"
            );
        }
    }
    let mut count = 0;
    for source in &selection.repositories {
        if let Some(blobs) = required.remove(source.pin.name.as_str()) {
            count += blobs.len();
            let root = Root::open(&source.repository)?;
            let mut remaining = BTreeMap::new();
            for (hash, length) in blobs {
                if let Some(compressed) = packaged_payload(&root, hash)? {
                    copy_compressed_payload(compressed, &mut tempfile::tempfile()?, hash, length)?;
                } else {
                    remaining.insert(hash, length);
                }
            }
            fetch_repository_payloads(&source.repository, &source.pin.name, &source.key, remaining)
                .with_context(|| format!("fetching pinned toolchain for {}", source.pin.name))?;
        }
    }
    ensure!(
        required.is_empty(),
        "toolchain payload has no configured publisher"
    );
    Ok(count)
}

fn packaged_payload(repo: &Root, hash: &str) -> Result<Option<File>> {
    match repo.file(&compressed_payload_name(hash)) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.downcast_ref() == Some(&rustix::io::Errno::NOENT) => Ok(None),
        Err(error) => Err(error),
    }
}

fn prepare_toolchain(
    path: &Path,
    location: BuildToolchain<'_>,
    recipe: &BuildRecipe,
) -> Result<Toolchain> {
    let selection = resolve_toolchain(location, recipe)?;
    let paths_by_publisher: BTreeMap<_, _> = selection
        .repositories
        .iter()
        .map(|source| (source.pin.name.as_str(), source.repository.as_path()))
        .collect();
    let paths = &selection.paths;
    for (name, managed) in paths {
        let (top, _) = name.split_once('/').unwrap_or((name, ""));
        if MOUNTS.contains(&top) {
            continue;
        }
        let file = path.join(name);
        match &managed.node {
            Node::Dir { .. } => {
                fs::create_dir(&file).with_context(|| format!("creating {}", file.display()))?;
                set_mode(&file, 0o755)?;
            }
            Node::Symlink { target, .. } => symlink(target, &file)?,
            Node::Hardlink { .. } => {}
            Node::File {
                mode, sha256, size, ..
            } => {
                let publisher = selection.file_publisher(managed)?;
                let mut destination = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create_new(true)
                    .open(&file)?;
                let repository = paths_by_publisher[publisher];
                (|| {
                    if let Some(compressed) = packaged_payload(&Root::open(repository)?, sha256)? {
                        copy_compressed_payload(compressed, &mut destination, sha256, *size)
                    } else {
                        stage_blob(repository, &managed.node, &mut destination)
                    }
                })()
                .with_context(|| format!("materializing toolchain file {name}"))?;
                let mode = if mode & 0o111 == 0 { 0o444 } else { 0o555 };
                destination.set_permissions(fs::Permissions::from_mode(mode))?;
            }
            Node::Special => bail!("unexpected special file in toolchain"),
        }
    }
    for (name, managed) in paths {
        if let Node::Hardlink { target } = &managed.node {
            fs::hard_link(path.join(target), path.join(name))
                .with_context(|| format!("linking toolchain file {name} to {target}"))?;
        }
    }
    for mount in MOUNTS {
        fs::create_dir(path.join(mount))?;
        set_mode(&path.join(mount), 0o755)?;
        normalize(&path.join(mount), recipe.epoch)?;
    }
    // The mount destination must exist before the root is mounted read-only.
    File::create(path.join("recipe/build.sh"))?;
    normalize(&path.join("recipe"), recipe.epoch)?;
    for name in paths.keys().rev() {
        normalize(&path.join(name), recipe.epoch)?;
    }
    set_mode(path, 0o755)?;
    normalize(path, recipe.epoch)?;
    Ok(selection.evidence())
}

impl ResolvedToolchain {
    fn file_publisher(&self, managed: &Managed) -> Result<&str> {
        let owner = managed.owners.first().context("unowned toolchain file")?;
        Ok(&self.installed[owner].published.manifest.publisher)
    }

    fn evidence(self) -> Toolchain {
        Toolchain {
            publishers: self
                .repositories
                .into_iter()
                .map(|source| source.pin)
                .collect(),
            package_manifests: self
                .installed
                .into_iter()
                .map(|(name, package)| {
                    let published = package.published;
                    (
                        name,
                        PinnedPackage {
                            publisher: published.manifest.publisher,
                            version: published.manifest.version,
                            sha256: published.sha256,
                        },
                    )
                })
                .collect(),
            absent_bootstrap_packages: self.absent,
        }
    }
}

/// The expanded manifests and payload digests of one build run.
struct Built {
    manifests: Vec<Manifest>,
    artifacts: BTreeMap<String, FileDigest>,
}

fn run(
    work: &Path,
    recipe: &BuildRecipe,
    templates: &[Template],
    jobs: u32,
    proto: Option<&Path>,
    keep: Option<&Path>,
) -> Result<Built> {
    let output = TempDir::new_in(work)?;
    let status = sandbox::run(
        work,
        output.path(),
        recipe,
        &recipe.sandbox,
        jobs,
        sandbox::Mode::Build {
            script: &work.join("build.sh"),
            keep,
        },
    )?;
    ensure!(status.success(), "isolated build failed with {status}");
    let epoch = recipe.epoch;
    let root = Root::open(output.path())?;
    let tree = expand::scan(&root)?;
    let mut manifests = expand::expand(templates, &recipe.discard, &tree)?;
    if recipe.strip {
        let (splits, debug) = strip::plan(&root, &manifests, &recipe.arch)?;
        if !splits.is_empty() {
            let script = work.join("strip.sh");
            if script.symlink_metadata().is_ok() {
                fs::remove_file(&script)?;
            }
            fs::write(&script, strip::script(&splits))
                .with_context(|| format!("writing {}", script.display()))?;
            set_mode(&script, 0o444)?;
            normalize(&script, epoch)?;
            let status = sandbox::run(
                work,
                output.path(),
                recipe,
                // Stripping runs only the toolchain's objcopy.
                &BTreeSet::new(),
                jobs,
                sandbox::Mode::Build {
                    script: &script,
                    keep: None,
                },
            )?;
            ensure!(
                status.success(),
                "stripping ELF outputs failed with {status}"
            );
            strip::finish(&root, &splits)?;
            for (manifest, actions) in manifests.iter_mut().zip(debug) {
                manifest.action.extend(actions);
                manifest
                    .validate(false)
                    .with_context(|| format!("adding debug information to {}", manifest.name))?;
            }
        }
    }
    let paths: BTreeSet<&str> = manifests.iter().flat_map(Manifest::payload_paths).collect();
    let mut artifacts = BTreeMap::new();
    let mut tree = proto
        .map(|proto| StagedTree::open(proto, epoch))
        .transpose()?;
    for path in paths {
        let source = root
            .file(path)
            .with_context(|| format!("opening declared build output {path}"))?;
        let size = source.metadata()?.len();
        let mut source = source.take(size.saturating_add(1));
        let artifact = if let Some(tree) = &mut tree {
            let mut file = tree.create(path)?;
            ensure!(
                io::copy(&mut source, &mut file)? == size,
                "build output changed size at {path}"
            );
            file.rewind()?;
            let hash = digest_reader(&mut file)?;
            tree.normalize_file(&file, 0o644)?;
            FileDigest { sha256: hash, size }
        } else {
            FileDigest {
                sha256: digest_reader(&mut source)?,
                size,
            }
        };
        artifacts.insert(path.to_owned(), artifact);
    }
    if let Some(tree) = tree {
        tree.finish()?;
    }
    Ok(Built {
        manifests,
        artifacts,
    })
}
