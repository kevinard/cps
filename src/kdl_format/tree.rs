use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    num::NonZeroUsize,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use kdl::KdlDocument;

use crate::{
    model::{validate_name, validate_path, validate_publisher},
    repo::read_limited,
};

use super::{Fields, document, one, schema};

const TREE_CONFIG_LIMIT: u64 = 64 * 1024;

/// An upstream publisher repository that recipes in this tree build and install against.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct UpstreamConfig {
    pub(crate) publisher: String,
    /// Path to the upstream `.cache` directory (relative to this repo root, or absolute).
    pub(crate) cache: PathBuf,
}

/// Declarative configuration of a CPS recipe repository (`repo.kdl`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TreeConfig {
    pub(crate) publisher: String,
    /// Directory containing recipes relative to the repo root (default: `"recipes"`).
    pub(crate) recipes_dir: PathBuf,
    /// Default worker environment package (for example `"build/sandbox"`).
    pub(crate) worker_environment: Option<String>,
    /// Ordered upstream publishers resolved alongside this repository.
    pub(crate) upstreams: Vec<UpstreamConfig>,
    /// Path prefixes that packages must never ship (for example `"var"`).
    pub(crate) forbid_prefixes: Vec<String>,
    /// Recipes that must build exclusively (never concurrently with another
    /// recipe, receiving the full worker CPU budget), named as `CATEGORY/NAME`.
    pub(crate) exclusive_recipes: BTreeSet<String>,
    /// Recipes whose build trees are kept, named as `CATEGORY/NAME`, with the
    /// number of published versions to keep them for.
    pub(crate) keep_trees: BTreeMap<String, NonZeroUsize>,
}

/// Read and validate a recipe tree configuration (`repo.kdl`).
pub(crate) fn read_tree_config(path: &Path) -> Result<TreeConfig> {
    let bytes = read_limited(
        File::open(path).with_context(|| format!("opening {}", path.display()))?,
        TREE_CONFIG_LIMIT,
    )?;
    parse(std::str::from_utf8(&bytes).context("repo.kdl is not UTF-8")?)
        .with_context(|| format!("parsing recipe tree configuration {}", path.display()))
}

fn parse(text: &str) -> Result<TreeConfig> {
    let doc = document(text)?;
    schema(&doc, super::Kind::RecipeTree)?;
    ensure!(
        doc.nodes().len() == 2,
        "expected schema-version and tree nodes"
    );
    let node = one(&doc, "tree")?;
    let fields = Fields::read(node, 0, &["publisher"], true)?;
    let publisher = fields.required_string("publisher")?;
    validate_publisher(&publisher).context("invalid tree publisher")?;

    let mut recipes_dir: Option<PathBuf> = None;
    let mut worker_environment: Option<String> = None;
    let mut upstreams = Vec::new();
    let mut seen_upstreams = BTreeSet::new();
    let mut forbid_prefixes = Vec::new();
    let mut exclusive_recipes = BTreeSet::new();
    let mut keep_trees = BTreeMap::new();

    for child in node.children().into_iter().flat_map(KdlDocument::nodes) {
        match child.name().value() {
            "recipes" => {
                let dir = Fields::read(child, 1, &[], false)?.string_arg(0)?;
                ensure!(!dir.is_empty(), "recipes directory must not be empty");
                ensure!(
                    recipes_dir.replace(PathBuf::from(dir)).is_none(),
                    "duplicate recipes node"
                );
            }
            "worker-environment" => {
                let name = Fields::read(child, 1, &[], false)?.string_arg(0)?;
                validate_name(&name).context("invalid worker-environment package")?;
                ensure!(
                    worker_environment.replace(name).is_none(),
                    "duplicate worker-environment node"
                );
            }
            "upstream" => {
                let f = Fields::read(child, 1, &["cache"], false)?;
                let up_pub = f.string_arg(0)?;
                validate_publisher(&up_pub).context("invalid upstream publisher")?;
                ensure!(
                    up_pub != publisher,
                    "upstream publisher {up_pub} cannot match tree publisher"
                );
                ensure!(
                    seen_upstreams.insert(up_pub.clone()),
                    "duplicate upstream publisher {up_pub}"
                );
                let cache = f.required_string("cache")?;
                ensure!(!cache.is_empty(), "upstream cache must not be empty");
                upstreams.push(UpstreamConfig {
                    publisher: up_pub,
                    cache: PathBuf::from(cache),
                });
            }
            "forbid-prefix" => {
                let prefix = Fields::read(child, 1, &[], false)?.string_arg(0)?;
                let trimmed = prefix.trim_matches('/');
                ensure!(!trimmed.is_empty(), "forbid-prefix must not be empty");
                forbid_prefixes.push(trimmed.to_owned());
            }
            "exclusive" => {
                let recipe = recipe_arg(&Fields::read(child, 1, &[], false)?)
                    .context("invalid exclusive recipe")?;
                ensure!(
                    exclusive_recipes.insert(recipe.clone()),
                    "duplicate exclusive recipe {recipe}"
                );
            }
            "keep-tree" => {
                let f = Fields::read(child, 1, &["versions"], false)?;
                let recipe = recipe_arg(&f).context("invalid keep-tree recipe")?;
                let versions = NonZeroUsize::new(f.integer("versions")?.unwrap_or(1))
                    .context("keep-tree versions must be at least 1")?;
                ensure!(
                    keep_trees.insert(recipe.clone(), versions).is_none(),
                    "duplicate keep-tree recipe {recipe}"
                );
            }
            other => bail!("unexpected tree node {other}"),
        }
    }

    Ok(TreeConfig {
        publisher,
        recipes_dir: recipes_dir.unwrap_or_else(|| PathBuf::from("recipes")),
        worker_environment,
        upstreams,
        forbid_prefixes,
        exclusive_recipes,
        keep_trees,
    })
}

/// Read a node's recipe directory argument, `CATEGORY/NAME`.
fn recipe_arg(fields: &Fields<'_>) -> Result<String> {
    let recipe = fields.string_arg(0)?;
    let trimmed = recipe.trim_matches('/');
    ensure!(!trimmed.is_empty(), "the recipe must not be empty");
    validate_path(trimmed)?;
    Ok(trimmed.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_minimal_tree_configs() -> Result<()> {
        let core = parse(
            r#"
schema-version 1 kind="recipe-tree"
tree publisher="canopa" {
    worker-environment "build/sandbox"
    forbid-prefix "var"
    exclusive "library/llvm"
    exclusive "system/kernel/"
    keep-tree "system/kernel/"
    keep-tree "library/llvm" versions=2
}
"#,
        )?;
        assert_eq!(core.publisher, "canopa");
        assert_eq!(core.recipes_dir, Path::new("recipes"));
        assert_eq!(core.worker_environment.as_deref(), Some("build/sandbox"));
        assert!(core.upstreams.is_empty());
        assert_eq!(core.forbid_prefixes, vec!["var"]);
        assert_eq!(
            core.exclusive_recipes,
            BTreeSet::from(["library/llvm".to_owned(), "system/kernel".to_owned()])
        );

        assert_eq!(
            core.keep_trees
                .iter()
                .map(|(recipe, versions)| (recipe.as_str(), versions.get()))
                .collect::<Vec<_>>(),
            [("library/llvm", 2), ("system/kernel", 1)]
        );

        let extra = parse(
            r#"
schema-version 1 kind="recipe-tree"
tree publisher="canopa-extra" {
    worker-environment "build/sandbox"
    upstream "canopa" cache="../cps-packages/.cache"
    upstream "canopa-desktop" cache="../cps-packages-desktop/.cache"
    forbid-prefix "var"
}
"#,
        )?;
        assert_eq!(extra.upstreams.len(), 2);
        assert_eq!(extra.upstreams[0].publisher, "canopa");
        assert_eq!(extra.upstreams[1].publisher, "canopa-desktop");
        Ok(())
    }

    #[test]
    fn rejects_invalid_tree_configs() {
        for bad in [
            r#"schema-version 1 kind="recipe-tree"
tree publisher="canopa" { upstream "canopa" cache="../.cache" }"#,
            r#"schema-version 1 kind="recipe-tree"
tree publisher="extra" { upstream "canopa" }"#,
            r#"schema-version 1 kind="recipe-tree"
tree publisher="extra" {
    upstream "canopa" cache="../a"
    upstream "canopa" cache="../b"
}"#,
            r#"schema-version 1 kind="recipe-tree"
tree publisher="canopa" { unknown-node "x" }"#,
            r#"schema-version 1 kind="recipe-tree"
tree publisher="canopa" { exclusive "" }"#,
            r#"schema-version 1 kind="recipe-tree"
tree publisher="canopa" { exclusive "../escape" }"#,
            r#"schema-version 1 kind="recipe-tree"
tree publisher="canopa" {
    exclusive "library/llvm"
    exclusive "library/llvm"
}"#,
            r#"schema-version 1 kind="recipe-tree"
tree publisher="canopa" { keep-tree "system/kernel" versions=0 }"#,
            r#"schema-version 1 kind="recipe-tree"
tree publisher="canopa" {
    keep-tree "system/kernel"
    keep-tree "system/kernel" versions=2
}"#,
        ] {
            assert!(parse(bad).is_err(), "accepted invalid config:\n{bad}");
        }
    }
}
