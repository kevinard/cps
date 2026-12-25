//! `cps rebuild`: reproduce a published package and compare it with what its
//! publisher signed, or build and publish an edited copy of its recipe.

mod local;
mod worker;

use std::{
    ffi::OsString,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, bail, ensure};
use rustix::process::geteuid;
use serde::Serialize;
use tempfile::TempDir;

use crate::{
    build::{
        read_expanded_output,
        sources::{SourceInput, cache_sources},
    },
    image::{Image, Publisher, State, root::Root},
    kdl_format::build::{self, BuildRecipe, PublisherPin},
    model::{Manifest, PackageSpec, Version, digest},
    orchestrate::{RepinRequest, repin_recipes},
    repo::{self, catalog_index, release::sync_rebuild_cache},
};

pub(crate) use local::LocalStore;

/// The publisher of the packages a machine builds for itself.
pub(crate) const LOCAL_PUBLISHER: &str = "local";

/// Names the published package that an edited recipe started from.
const BASE: &str = ".published";

/// How a rebuild compares with the published package.
pub(crate) enum Verdict {
    /// Every file and manifest of the build matches.
    Match {
        payloads: usize,
    },
    Differs(anyhow::Error),
}

/// Where rebuilds keep things between runs.
struct Directories {
    /// Sources and toolchains, safe to delete.
    cache: PathBuf,
    /// Edited recipes, one directory per package.
    recipes: PathBuf,
}

impl Directories {
    /// The system's directories for root, else the calling user's.
    fn new() -> Result<Self> {
        if geteuid().is_root() {
            return Ok(Self {
                cache: "/var/cache/cps/rebuild".into(),
                recipes: "/var/lib/cps/rebuild".into(),
            });
        }
        let base = |variable: &str, default: &str| -> Result<PathBuf> {
            if let Some(path) = std::env::var_os(variable).filter(|path| !path.is_empty()) {
                return Ok(path.into());
            }
            let home = std::env::var_os("HOME").context("HOME is not set")?;
            Ok(Path::new(&home).join(default))
        };
        Ok(Self {
            cache: base("XDG_CACHE_HOME", ".cache")?.join("cps/rebuild"),
            recipes: base("XDG_DATA_HOME", ".local/share")?.join("cps/rebuild"),
        })
    }
}

/// One package's recorded build, extracted into a work directory.
pub(crate) struct Rebuild<'a> {
    root: &'a Path,
    state: State,
    directories: Directories,
    work: TempDir,
    publisher: Publisher,
    id: String,
    /// The archived recipe, with its templates next to it.
    recipe: PathBuf,
}

/// Which toolchain catalogs a build uses.
#[derive(Clone, Copy)]
enum Toolchain {
    /// The ones the published package was built with.
    Pinned,
    /// The publishers' current ones.
    Current,
}

impl<'a> Rebuild<'a> {
    /// Extract the build inputs of `package` from its publisher's catalog.
    /// Without a version, choose the installed one if `installed` is set,
    /// else the newest.
    pub(crate) fn new(root: &'a Path, package: &str, installed: bool) -> Result<Self> {
        let image = Image::open_query(root)?;
        let state = image.state()?;
        let (publisher, id, _) = select(&state, package, installed)?;
        let directories = Directories::new()?;
        fs::create_dir_all(&directories.cache)
            .with_context(|| format!("creating {}", directories.cache.display()))?;
        // Builds need disk space, so the work directory sits with the cache
        // rather than in a memory-backed /tmp.
        let work = tempfile::Builder::new()
            .prefix("work-")
            .tempdir_in(&directories.cache)?;
        let mut rebuild = Self {
            root,
            state,
            directories,
            work,
            publisher,
            id,
            recipe: PathBuf::new(),
        };
        let key = rebuild.trust_root(&rebuild.publisher.name, &rebuild.publisher.key)?;
        let publisher = &rebuild.publisher;
        rebuild.recipe = repo::export_rebuild_inputs(
            &publisher.repo,
            &publisher.name,
            &key,
            &rebuild.id,
            None,
            &rebuild.work.path().join("inputs"),
        )?;
        Ok(rebuild)
    }

    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    /// Rebuild the package with the toolchain it was published with, and
    /// compare the result with the signed catalog. Copies the build to
    /// `output` if given.
    pub(crate) fn verify(&self, output: Option<&Path>) -> Result<Verdict> {
        let bundle = self.build(&self.recipe, None, Toolchain::Pinned, output)?;
        let publisher = &self.publisher;
        let key = self.trust_root(&publisher.name, &publisher.key)?;
        Ok(
            match repo::verify_rebuild(
                &publisher.repo,
                &publisher.name,
                &key,
                &self.id,
                None,
                &bundle,
                None,
            ) {
                Ok(payloads) => Verdict::Match { payloads },
                Err(error) => Verdict::Differs(error),
            },
        )
    }

    /// The directory that holds the package's edited recipe. Packages of one
    /// recipe share it, under the name of the first.
    fn recipe_directory(&self) -> Result<PathBuf> {
        let recipe = build::parse(&fs::read_to_string(&self.recipe)?)?;
        let first = recipe
            .manifests
            .first()
            .context("the recipe builds no package")?;
        let template = self.recipe.with_file_name(&first.path);
        let template = build::parse_template(&fs::read_to_string(template)?, &recipe)?;
        Ok(self.directories.recipes.join(&template.manifest.name))
    }

    /// Open the package's recipe directory in the user's editor, starting it
    /// from the published recipe the first time.
    pub(crate) fn edit(&self) -> Result<()> {
        let directory = self.recipe_directory()?;
        if !directory.try_exists()? {
            let source = self.recipe.parent().context("missing recipe directory")?;
            copy_tree(source, &directory)?;
            fs::write(directory.join(BASE), &self.id)?;
        }
        let base = fs::read_to_string(directory.join(BASE)).unwrap_or_default();
        if base != self.id {
            eprintln!(
                "Your recipe starts from {base}, and {} is available. Delete {} to start again from it.",
                self.id,
                directory.display()
            );
        }
        let recipe = self.edited_recipe(&directory)?;
        let mut files = vec![recipe.clone()];
        files.extend(
            build::parse(&fs::read_to_string(&recipe)?)?
                .manifests
                .iter()
                .map(|pin| directory.join(&pin.path)),
        );
        let editor = ["SUDO_EDITOR", "VISUAL", "EDITOR"]
            .into_iter()
            .find_map(|name| std::env::var_os(name).filter(|value| !value.is_empty()))
            .unwrap_or_else(|| "vi".into());
        // The variable may hold arguments, as in `code --wait`.
        let mut command = OsString::from("exec ");
        command.push(&editor);
        command.push(" \"$@\"");
        let status = Command::new("sh")
            .arg("-c")
            .arg(command)
            .arg("sh")
            .args(&files)
            .current_dir(&directory)
            .status()
            .context("starting the editor")?;
        ensure!(
            status.success(),
            "{} exited with {status}",
            editor.display()
        );
        Ok(())
    }

    fn edited_recipe(&self, directory: &Path) -> Result<PathBuf> {
        let name = self.recipe.file_name().context("missing recipe name")?;
        let recipe = directory.join(name);
        ensure!(
            recipe.is_file(),
            "{} is missing; delete {} to start from the published recipe",
            recipe.display(),
            directory.display()
        );
        Ok(recipe)
    }

    /// Build the package's edited recipe with current toolchains, as packages
    /// of the local publisher. With `store`, publish them there. Returns the
    /// IDs of the packages.
    pub(crate) fn build_edited(
        &self,
        store: Option<&LocalStore>,
        output: Option<&Path>,
    ) -> Result<Vec<String>> {
        let directory = self.recipe_directory()?;
        let original = self.edited_recipe(&directory)?;
        // Local versions and pins go into a copy, so the user's files only
        // ever hold their own edits.
        let edited = self.work.path().join("edited");
        copy_tree(&directory, &edited)?;
        let recipe = edited.join(original.file_name().context("missing recipe name")?);
        let build = store.map_or(Ok(1), LocalStore::next_build)?;
        let localized = |version: &Version| version.local_build(build);
        let text = fs::read_to_string(&recipe)?;
        for template in &build::parse(&text)?.manifests {
            let path = edited.join(&template.path);
            let text =
                fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
            fs::write(
                &path,
                build::localize_template(&text, LOCAL_PUBLISHER, localized)?,
            )?;
        }
        fs::write(&recipe, build::localize_recipe(&text, localized)?)?;

        let bundle = self.build(&recipe, Some(&edited), Toolchain::Current, output)?;
        let bundle = Root::open(&bundle)?;
        let recipe = build::parse(&fs::read_to_string(&recipe)?)?;
        let manifests = recipe
            .manifests
            .iter()
            .map(|pin| {
                let text = fs::read_to_string(edited.join(&pin.path))?;
                read_expanded_output(&bundle, &recipe, &build::parse_template(&text, &recipe)?)
            })
            .collect::<Result<Vec<_>>>()?;
        match store {
            Some(store) => store.publish(&bundle.subdir("proto")?, manifests),
            None => Ok(manifests.iter().map(Manifest::id).collect()),
        }
    }

    /// The built packages to install: the one asked for, and the others that
    /// are already installed, since they come from the same recipe.
    pub(crate) fn to_install(&self, mut built: Vec<String>) -> Result<Vec<String>> {
        let wanted = PackageSpec::parse(&self.id)?.name;
        built.retain(|id| {
            PackageSpec::parse(id).is_ok_and(|spec| {
                spec.name == wanted || self.state.installed.contains_key(spec.name)
            })
        });
        ensure!(
            !built.is_empty(),
            "the edited recipe no longer builds {wanted}"
        );
        Ok(built)
    }

    /// Fetch the inputs of `recipe`, build it, and return the bundle. Sources
    /// may also come from the directory `local`.
    fn build(
        &self,
        recipe: &Path,
        local: Option<&Path>,
        toolchain: Toolchain,
        output: Option<&Path>,
    ) -> Result<PathBuf> {
        if let Some(output) = output {
            ensure!(
                output.symlink_metadata().is_err(),
                "{} already exists",
                output.display()
            );
        }
        let config = self.toolchain_config(recipe, toolchain)?;
        let publisher = &self.publisher;
        let sources = self.directories.cache.join("sources");
        let archived =
            repo::has_source_archive(&publisher.repo, &publisher.name, &publisher.key, &self.id)?;
        if archived {
            repo::fetch_build_sources(
                &publisher.repo,
                &publisher.name,
                &self.trust_root(&publisher.name, &publisher.key)?,
                &self.id,
                None,
                &sources,
            )?;
        }
        cache_sources(recipe, &sources, SourceInput::Fetch { local })?;
        eprintln!("Fetching the toolchain…");
        crate::fetch_toolchain(recipe, &config, &crate::BuildWorker::default())?;
        match local {
            None => eprintln!("Building {}…", self.id),
            Some(_) => eprintln!("Building your edits of {}…", self.id),
        }
        let bundle = worker::build(self.work.path(), recipe, &config, &sources)?;
        if let Some(output) = output {
            copy_tree(&bundle, output)?;
        }
        Ok(bundle)
    }

    /// Write a toolchain configuration for the publishers that `recipe` pins,
    /// syncing their catalogs. For the current catalogs, repin the recipe.
    fn toolchain_config(&self, recipe: &Path, toolchain: Toolchain) -> Result<PathBuf> {
        let parsed: BuildRecipe = build::parse(&fs::read_to_string(recipe)?)?;
        let mut config = String::from("schema-version 1 kind=\"toolchain-config\"\n");
        let mut repin = RepinRequest {
            catalogs: Vec::new(),
            trust_roots: Vec::new(),
            manifests: true,
            local_sources: true,
            sources: Vec::new(),
        };
        for pin in &parsed.toolchain {
            let name = &pin.name;
            let publisher = self.state.publishers.get(name).with_context(|| {
                format!("the recipe builds with packages from {name}, which is not a publisher of this image")
            })?;
            let (repository, current) = self.toolchain_repository(publisher, pin, toolchain)?;
            let key = match toolchain {
                Toolchain::Pinned => pinned_trust_root(&repository, publisher, pin)?,
                Toolchain::Current => publisher.key.clone(),
            };
            let key = self.trust_root(name, &key)?;
            config.push_str(&format!(
                "publisher {} {{\n    repository {}\n    trust-root {}\n}}\n",
                quoted(name),
                quoted_path(&repository)?,
                quoted_path(&key)?
            ));
            repin.catalogs.push(format!("{name}={current}"));
            repin.trust_roots.push(key);
        }
        if let Toolchain::Current = toolchain {
            repin_recipes(&[recipe.to_owned()], &repin, true)?;
        }
        let path = self.work.path().join("toolchain.kdl");
        fs::write(&path, config)?;
        Ok(path)
    }

    /// The repository that holds a toolchain publisher's catalog, and the
    /// digest of its current one. A mirrored publisher gets a cache apart from
    /// the image's own, so a build never adds to what the image keeps.
    fn toolchain_repository(
        &self,
        publisher: &Publisher,
        pin: &PublisherPin,
        toolchain: Toolchain,
    ) -> Result<(PathBuf, String)> {
        let name = &publisher.name;
        if !publisher.repo.join(".tuf").try_exists()? {
            return Ok((publisher.repo.clone(), repo::read_current(&publisher.repo)?));
        }
        let repository = self.directories.cache.join("repositories").join(name);
        fs::create_dir_all(&repository)?;
        eprintln!("Syncing the catalog of {name}…");
        let pin = match toolchain {
            Toolchain::Pinned => Some(pin.catalog_sha256.as_str()),
            Toolchain::Current => None,
        };
        let current = sync_rebuild_cache(&repository, self.root, publisher, pin).with_context(
            || match pin {
                Some(pin) => format!(
                    "{} was built with catalog {pin} of {name}, which must still be available",
                    self.id
                ),
                None => format!("syncing the catalog of {name}"),
            },
        )?;
        Ok((repository, current))
    }

    /// Write a trust root to the work directory and return its path.
    fn trust_root(&self, publisher: &str, key: &[u8]) -> Result<PathBuf> {
        let path = self
            .work
            .path()
            .join(format!("{publisher}-{}.trust.json", &digest(key)[..12]));
        fs::write(&path, key)?;
        Ok(path)
    }
}

/// The publisher, package ID, and version that `package` selects. Local
/// builds are never selected: they have no published recipe.
fn select(state: &State, package: &str, installed: bool) -> Result<(Publisher, String, Version)> {
    let spec = PackageSpec::parse(package)?;
    let current = state
        .installed
        .get(spec.name)
        .map(|package| &package.published.manifest)
        .filter(|manifest| manifest.publisher != LOCAL_PUBLISHER);
    ensure!(
        spec.publisher != Some(LOCAL_PUBLISHER),
        "{package} was built on this machine; name the package without its publisher"
    );
    // The publisher of the installed package comes first, then image order.
    let mut publishers: Vec<_> = state
        .publishers
        .as_slice()
        .iter()
        .filter(|publisher| {
            publisher.name != LOCAL_PUBLISHER
                && spec.publisher.is_none_or(|name| name == publisher.name)
        })
        .collect();
    publishers.sort_by_key(|publisher| {
        current.is_none_or(|manifest| manifest.publisher != publisher.name)
    });
    let wanted = spec.version.as_ref().or_else(|| {
        current
            .filter(|manifest| {
                installed && spec.publisher.is_none_or(|name| name == manifest.publisher)
            })
            .map(|manifest| &manifest.version)
    });
    for publisher in publishers {
        let index = catalog_index(&publisher.repo, &publisher.name, &publisher.key, None)?;
        let newest = index
            .entries
            .iter()
            .filter(|(_, entry)| entry.supports_architecture(&state.settings.arch))
            .filter_map(|(id, _)| {
                let entry = PackageSpec::parse(id).ok()?;
                let version = entry.version?;
                (entry.name == spec.name && wanted.is_none_or(|wanted| *wanted == version))
                    .then_some((version, id))
            })
            .max();
        if let Some((version, id)) = newest {
            return Ok((publisher.clone(), id.clone(), version));
        }
    }
    match wanted {
        Some(version) => bail!("no publisher offers {}@{version}", spec.name),
        None => bail!("no publisher offers {package}"),
    }
}

/// A package built on this machine that its publisher has since updated.
#[derive(Debug, Serialize)]
pub(crate) struct OutdatedBuild {
    pub package: String,
    pub installed: Version,
    pub publisher: String,
    pub available: Version,
}

impl std::fmt::Display for OutdatedBuild {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            package,
            installed,
            publisher,
            available,
        } = self;
        write!(
            f,
            "{package} {installed} was built on this machine, and {publisher} has {available}. \
             Build it again with cps rebuild --edit --install {package}, or return to the \
             published package with cps install cps://{publisher}/{package}."
        )
    }
}

/// The installed local builds that another publisher has a newer version of.
pub(crate) fn outdated_builds(root: &Path) -> Result<Vec<OutdatedBuild>> {
    let state = Image::open_query(root)?.state()?;
    let mut outdated = Vec::new();
    for (name, package) in &state.installed {
        let manifest = &package.published.manifest;
        if manifest.publisher != LOCAL_PUBLISHER {
            continue;
        }
        // Its publisher may have dropped the package since.
        let Ok((publisher, _, available)) = select(&state, name, false) else {
            continue;
        };
        if available.semantic() > manifest.version.semantic() {
            outdated.push(OutdatedBuild {
                package: name.clone(),
                installed: manifest.version.clone(),
                publisher: publisher.name,
                available,
            });
        }
    }
    Ok(outdated)
}

/// The version of the publisher's trust root that a recipe pins, checked
/// against the image's own.
fn pinned_trust_root(
    repository: &Path,
    publisher: &Publisher,
    pin: &PublisherPin,
) -> Result<Vec<u8>> {
    if digest(&publisher.key) == pin.key_sha256 {
        return Ok(publisher.key.clone());
    }
    for version in 1.. {
        let path = repo::trust_root_path(repository, version);
        if !path.try_exists()? {
            break;
        }
        let key = repo::read_trust_root(&path)?;
        if digest(&key) == pin.key_sha256 {
            ensure!(
                repo::same_trust_root(&key, &publisher.key)?,
                "the recipe pins a trust root of {} that this image does not trust",
                publisher.name
            );
            return Ok(key);
        }
    }
    bail!(
        "the recipe pins a trust root of {} that this image does not know",
        publisher.name
    )
}

/// Copy files and directories, readable by the build account.
fn copy_tree(source: &Path, destination: &Path) -> Result<()> {
    let info = source
        .symlink_metadata()
        .with_context(|| format!("reading {}", source.display()))?;
    let copying = || format!("copying {}", source.display());
    let readable = if info.is_dir() {
        fs::create_dir_all(destination).with_context(copying)?;
        for entry in fs::read_dir(source).with_context(copying)? {
            let entry = entry?;
            copy_tree(&entry.path(), &destination.join(entry.file_name()))?;
        }
        0o755
    } else {
        ensure!(
            info.is_file(),
            "{} is not a regular file or directory",
            source.display()
        );
        fs::copy(source, destination).with_context(copying)?;
        0o444
    };
    let mode = info.permissions().mode() | readable;
    fs::set_permissions(destination, fs::Permissions::from_mode(mode)).with_context(copying)
}

fn quoted(text: &str) -> String {
    kdl::KdlValue::String(text.to_owned()).to_string()
}

fn quoted_path(path: &Path) -> Result<String> {
    let path = fs::canonicalize(path)?;
    Ok(quoted(path.to_str().context("path is not UTF-8")?))
}
