//! Parsers for upstream update policy (`<tree>/updates.kdl`) and per-recipe
//! update strategies (`recipes/CATEGORY/NAME/updates.kdl`).
//!
//! Tree-level policy (`<tree>/updates.kdl`, `kind="tree-updates"`):
//! ```kdl
//! schema-version 1 kind="tree-updates"
//! updates {
//!     watchlist "system/kernel-unsigned" "library/openssl"
//!     ignore "system/cps"
//!     directory-host "ftp.gnu.org" "xorg.freedesktop.org"
//! }
//! ```
//!
//! Per-recipe strategy (`recipes/CATEGORY/NAME/updates.kdl`, `kind="recipe-updates"`):
//! ```kdl
//! schema-version 1 kind="recipe-updates"
//! updates {
//!     source "regex"
//!     url "https://www.kernel.org/releases.json"
//!     regex "\"latest_stable\"\\s*:\\s*\\{\\s*\"version\"\\s*:\\s*\"([^\"]+)\""
//! }
//! ```
//! Or to exclude a recipe from upstream checks:
//! ```kdl
//! schema-version 1 kind="recipe-updates"
//! updates ignore=#true
//! ```

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    path::Path,
};

use anyhow::{Context, Result, bail, ensure};
use kdl::{KdlDocument, KdlValue};

use crate::{model::validate_path, repo::read_limited};

use super::{Fields, Kind, document, one, schema};

const TREE_UPDATES_LIMIT: u64 = 256 * 1024;
const RECIPE_UPDATES_LIMIT: u64 = 64 * 1024;

/// A TOML-serializable property value passed through to an `nvchecker` table.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum NvValue {
    String(String),
    Int(i64),
    Bool(bool),
}

impl NvValue {
    /// Render this value as a valid TOML literal.
    pub(crate) fn to_toml(&self) -> String {
        match self {
            Self::String(s) => toml_quote(s),
            Self::Int(n) => n.to_string(),
            Self::Bool(b) => if *b { "true" } else { "false" }.to_owned(),
        }
    }
}

/// Tree-level global update policy parsed from `<tree>/updates.kdl`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct TreeUpdatesConfig {
    /// High-priority recipes checked by `--watchlist-only` and surfaced first.
    pub(crate) watchlist: BTreeSet<String>,
    /// Recipes excluded from upstream version checks at the repository level.
    pub(crate) ignore: BTreeSet<String>,
    /// Hosts serving flat HTML directory listings at tarball parent URLs, for
    /// which `cps` may derive an `nvchecker` `regex` rule from `build.kdl`.
    pub(crate) directory_hosts: BTreeSet<String>,
}

/// Per-recipe update strategy parsed from `recipes/CATEGORY/NAME/updates.kdl`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct RecipeUpdatesConfig {
    /// Whether this recipe is excluded from upstream checks (`updates ignore=#true`).
    pub(crate) ignore: bool,
    /// `nvchecker` key-value properties for this recipe.
    pub(crate) props: BTreeMap<String, NvValue>,
}

/// Read and validate `<tree>/updates.kdl`.
pub(crate) fn read_tree_updates_config(path: &Path) -> Result<TreeUpdatesConfig> {
    let bytes = read_limited(
        File::open(path).with_context(|| format!("opening {}", path.display()))?,
        TREE_UPDATES_LIMIT,
    )?;
    parse_tree(std::str::from_utf8(&bytes).context("updates.kdl is not UTF-8")?)
        .with_context(|| format!("parsing tree updates policy {}", path.display()))
}

/// Read and validate `recipes/CATEGORY/NAME/updates.kdl`.
pub(crate) fn read_recipe_updates_config(path: &Path) -> Result<RecipeUpdatesConfig> {
    let bytes = read_limited(
        File::open(path).with_context(|| format!("opening {}", path.display()))?,
        RECIPE_UPDATES_LIMIT,
    )?;
    parse_recipe(std::str::from_utf8(&bytes).context("recipe updates.kdl is not UTF-8")?)
        .with_context(|| format!("parsing recipe updates strategy {}", path.display()))
}

pub(crate) fn parse_tree(text: &str) -> Result<TreeUpdatesConfig> {
    let doc = document(text)?;
    schema(&doc, Kind::TreeUpdates)?;
    ensure!(
        doc.nodes().len() == 2,
        "expected schema-version and updates nodes"
    );
    let node = one(&doc, "updates")?;
    Fields::read(node, 0, &[], true)?;

    let mut cfg = TreeUpdatesConfig::default();

    for child in node.children().into_iter().flat_map(KdlDocument::nodes) {
        match child.name().value() {
            "watchlist" => {
                ensure!(
                    child.children().is_none(),
                    "watchlist node must not have children"
                );
                let mut count = 0usize;
                for entry in child.entries() {
                    ensure!(
                        entry.name().is_none(),
                        "watchlist takes positional recipe names, not properties"
                    );
                    let raw = entry
                        .value()
                        .as_string()
                        .context("watchlist recipe names must be strings")?;
                    let id = validate_recipe_id(raw, "watchlist")?;
                    cfg.watchlist.insert(id);
                    count += 1;
                }
                ensure!(count > 0, "watchlist must name at least one recipe");
            }
            "ignore" => {
                ensure!(
                    child.children().is_none(),
                    "ignore node must not have children"
                );
                let mut count = 0usize;
                for entry in child.entries() {
                    ensure!(
                        entry.name().is_none(),
                        "ignore takes positional recipe names, not properties"
                    );
                    let raw = entry
                        .value()
                        .as_string()
                        .context("ignore recipe names must be strings")?;
                    let id = validate_recipe_id(raw, "ignore")?;
                    cfg.ignore.insert(id);
                    count += 1;
                }
                ensure!(count > 0, "ignore must name at least one recipe");
            }
            "directory-host" => {
                ensure!(
                    child.children().is_none(),
                    "directory-host node must not have children"
                );
                let mut count = 0usize;
                for entry in child.entries() {
                    ensure!(
                        entry.name().is_none(),
                        "directory-host takes positional hostnames, not properties"
                    );
                    let raw = entry
                        .value()
                        .as_string()
                        .context("directory-host entries must be strings")?;
                    let host = raw.trim().to_ascii_lowercase();
                    ensure!(
                        !host.is_empty()
                            && !host.contains('/')
                            && !host.contains("://")
                            && host
                                .bytes()
                                .all(|b| { b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-') }),
                        "invalid directory-host {raw:?}: expected a bare hostname"
                    );
                    cfg.directory_hosts.insert(host);
                    count += 1;
                }
                ensure!(count > 0, "directory-host must name at least one hostname");
            }
            other => bail!(
                "unexpected node {other:?} inside tree updates policy \
                 (per-recipe rules belong in recipes/CATEGORY/NAME/updates.kdl)"
            ),
        }
    }

    for id in &cfg.ignore {
        ensure!(
            !cfg.watchlist.contains(id),
            "recipe {id:?} cannot be listed in both watchlist and ignore"
        );
    }

    Ok(cfg)
}

pub(crate) fn parse_recipe(text: &str) -> Result<RecipeUpdatesConfig> {
    let doc = document(text)?;
    schema(&doc, Kind::RecipeUpdates)?;
    ensure!(
        doc.nodes().len() == 2,
        "expected schema-version and updates nodes"
    );
    let node = one(&doc, "updates")?;
    let fields = Fields::read(node, 0, &["ignore"], true)?;
    let ignore = fields
        .properties
        .get("ignore")
        .map(|v| v.as_bool().context("ignore must be #true or #false"))
        .transpose()?
        .unwrap_or(false);

    let mut props = BTreeMap::new();
    for child in node.children().into_iter().flat_map(KdlDocument::nodes) {
        let key = child.name().value();
        ensure!(
            child.children().is_none(),
            "property {key:?} must not have children"
        );
        let mut val: Option<NvValue> = None;
        for entry in child.entries() {
            ensure!(
                entry.name().is_none(),
                "property {key:?} takes a single positional value, not named properties"
            );
            ensure!(val.is_none(), "property {key:?} takes exactly one value");
            val = Some(kdl_to_nv_value(key, entry.value())?);
        }
        let val = val.with_context(|| format!("property {key:?} requires a value"))?;
        ensure!(
            props.insert(key.to_owned(), val).is_none(),
            "duplicate property {key:?}"
        );
    }

    if ignore {
        ensure!(
            props.is_empty(),
            "ignored recipe updates.kdl must not also set nvchecker properties"
        );
    } else {
        ensure!(
            !props.is_empty(),
            "recipe updates.kdl must set ignore=#true or at least one nvchecker property"
        );
    }

    Ok(RecipeUpdatesConfig { ignore, props })
}

fn validate_recipe_id(raw: &str, context: &str) -> Result<String> {
    let trimmed = raw.trim_matches('/');
    ensure!(
        !trimmed.is_empty() && trimmed.contains('/'),
        "invalid {context} recipe {raw:?}: expected CATEGORY/NAME"
    );
    validate_path(trimmed).with_context(|| format!("invalid {context} recipe {raw:?}"))?;
    Ok(trimmed.to_owned())
}

fn kdl_to_nv_value(key: &str, value: &KdlValue) -> Result<NvValue> {
    if let Some(s) = value.as_string() {
        Ok(NvValue::String(s.to_owned()))
    } else if let Some(b) = value.as_bool() {
        Ok(NvValue::Bool(b))
    } else if let Some(n) = value.as_integer() {
        let n = i64::try_from(n).with_context(|| format!("property {key:?} out of i64 range"))?;
        Ok(NvValue::Int(n))
    } else {
        bail!("property {key:?} must be a string, integer, or boolean")
    }
}

/// Format a string as a TOML basic string literal.
pub(crate) fn toml_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_tree_updates_kdl() {
        let cfg = parse_tree(
            r#"
            schema-version 1 kind="tree-updates"
            updates {
                watchlist "system/kernel-unsigned" "library/openssl"
                ignore "system/kernel" "system/cps"
                directory-host "ftp.gnu.org" "xorg.freedesktop.org"
            }
            "#,
        )
        .unwrap();
        assert!(cfg.watchlist.contains("system/kernel-unsigned"));
        assert!(cfg.watchlist.contains("library/openssl"));
        assert!(cfg.ignore.contains("system/kernel"));
        assert!(cfg.directory_hosts.contains("ftp.gnu.org"));
        assert!(cfg.directory_hosts.contains("xorg.freedesktop.org"));
    }

    #[test]
    fn rejects_per_recipe_nodes_in_tree_updates_kdl() {
        let err = parse_tree(
            r#"
            schema-version 1 kind="tree-updates"
            updates {
                recipe "library/gtk3" include_regex="3\\..*"
            }
            "#,
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("recipes/CATEGORY/NAME/updates.kdl")
        );
    }

    #[test]
    fn rejects_conflicting_ignore_and_watchlist() {
        let err = parse_tree(
            r#"
            schema-version 1 kind="tree-updates"
            updates {
                watchlist "system/kernel"
                ignore "system/kernel"
            }
            "#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("both watchlist and ignore"));
    }

    #[test]
    fn parses_per_recipe_updates_kdl() {
        let cfg = parse_recipe(
            r#"
            schema-version 1 kind="recipe-updates"
            updates {
                source "regex"
                url "https://www.kernel.org/releases.json"
                regex "\"latest_stable\"\\s*:\\s*\\{\\s*\"version\"\\s*:\\s*\"([^\"]+)\""
                tries 3
                use_latest_release #true
            }
            "#,
        )
        .unwrap();
        assert!(!cfg.ignore);
        assert_eq!(
            cfg.props.get("source"),
            Some(&NvValue::String("regex".into()))
        );
        assert_eq!(cfg.props.get("tries"), Some(&NvValue::Int(3)));
        assert_eq!(
            cfg.props.get("use_latest_release"),
            Some(&NvValue::Bool(true))
        );

        let ignored = parse_recipe(
            r#"
            schema-version 1 kind="recipe-updates"
            updates ignore=#true
            "#,
        )
        .unwrap();
        assert!(ignored.ignore);
        assert!(ignored.props.is_empty());

        assert!(
            parse_recipe(
                r#"
                schema-version 1 kind="recipe-updates"
                updates ignore=#true {
                    prefix "v"
                }
                "#,
            )
            .is_err()
        );
    }
}
