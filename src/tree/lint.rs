//! Offline lint and combined tree verification (`cps tree lint` / `cps tree check`).

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};

use crate::{
    orchestrate::{RepinRequest, build_order, repin_recipes},
    tree::{
        TreeContext, bump::split_version_line, discover_recipe_files, git_output, git_ref_exists,
        git_stdout,
    },
};

/// Result of running `cps tree check`.
#[derive(Debug, Default)]
pub(crate) struct CheckReport {
    pub(crate) warnings: Vec<String>,
    pub(crate) stale_pins: Vec<String>,
    pub(crate) lint_errors: Vec<String>,
}

impl CheckReport {
    pub(crate) fn has_problems(&self) -> bool {
        !self.stale_pins.is_empty() || !self.lint_errors.is_empty()
    }
}

/// Run the full offline CI check: manifest/source pins, build order, and lint.
pub(crate) fn check_tree(ctx: &TreeContext, check_distfiles: bool) -> Result<CheckReport> {
    let mut report = CheckReport::default();
    let recipes = discover_recipe_files(&ctx.recipes_root())?;
    if !recipes.is_empty() {
        let sources = if check_distfiles {
            vec![ctx.distfiles_dir()]
        } else {
            Vec::new()
        };
        let req = RepinRequest {
            catalogs: Vec::new(),
            trust_roots: Vec::new(),
            manifests: true,
            local_sources: true,
            sources,
        };
        let repin = repin_recipes(&recipes, &req, false)?;
        report.warnings.extend(repin.warnings);
        for rec in repin.recipes {
            for change in rec.changes {
                report.stale_pins.push(format!(
                    "stale {} {} {} -> {}",
                    rec.recipe.display(),
                    change.pin,
                    change.from,
                    change.to
                ));
            }
        }

        let order = build_order(&recipes)?;
        report.warnings.extend(order.warnings);
    }

    report.lint_errors = lint_tree(ctx)?;
    Ok(report)
}

/// Run manifest publisher, forbidden-prefix, placeholder, and track-suffix checks.
pub(crate) fn lint_tree(ctx: &TreeContext) -> Result<Vec<String>> {
    let mut errors = Vec::new();
    let recipes_root = ctx.recipes_root();

    let mut kdl_files = Vec::new();
    if recipes_root.is_dir() {
        collect_kdl_files(&recipes_root, &mut kdl_files)?;
    }

    for file in &kdl_files {
        let display_rel = file
            .strip_prefix(&ctx.root)
            .unwrap_or(file.as_path())
            .display()
            .to_string();
        let text =
            fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
        let kind = parse_schema_kind(&text);

        if kind.as_deref() == Some("package-manifest") {
            lint_package_manifest(ctx, &display_rel, &text, &mut errors);
        } else if kind.as_deref() != Some("build-recipe") {
            continue;
        }

        // Non-.in concrete files must not carry @PLACEHOLDER@ outside script """...""".
        if file.extension().is_none_or(|e| e != "in") {
            let mut in_script = false;
            for (idx, line) in text.lines().enumerate() {
                if line.starts_with("    script \"\"\"") {
                    in_script = true;
                    continue;
                }
                if in_script {
                    if line.starts_with("    \"\"\"") {
                        in_script = false;
                    }
                    continue;
                }
                if has_placeholder_token(line) {
                    errors.push(format!(
                        "{display_rel}:{}: concrete file has a template placeholder",
                        idx + 1
                    ));
                }
            }
        }
    }

    lint_track_suffixes(ctx, &recipes_root, &mut errors)?;
    errors.extend(crate::tree::updates::validate_updates_config(ctx)?);
    Ok(errors)
}

fn lint_package_manifest(
    ctx: &TreeContext,
    display_rel: &str,
    text: &str,
    errors: &mut Vec<String>,
) {
    let expected_pub = format!("publisher=\"{}\"", ctx.config.publisher);
    let has_expected_pub = text
        .lines()
        .any(|line| line.starts_with("package \"") && line.contains(&expected_pub));
    if !has_expected_pub {
        errors.push(format!(
            "{display_rel}: publisher must be {}",
            ctx.config.publisher
        ));
    }

    for (idx, line) in text.lines().enumerate() {
        let trimmed = line.trim_start();
        let action_rest = ["file ", "dir ", "symlink ", "hardlink ", "collect "]
            .iter()
            .find_map(|prefix| trimmed.strip_prefix(prefix));
        let Some(rest) = action_rest else {
            continue;
        };

        if let Some(path_rest) = rest.strip_prefix('"')
            && let Some(end) = path_rest.find('"')
        {
            let target = &path_rest[..end];
            for forbidden in &ctx.config.forbid_prefixes {
                if target == forbidden
                    || target
                        .strip_prefix(forbidden.as_str())
                        .is_some_and(|tail| tail.starts_with('/'))
                {
                    errors.push(format!(
                        "{display_rel}:{}: packages never ship files under /{forbidden}",
                        idx + 1
                    ));
                }
            }
        }
    }
}

fn lint_track_suffixes(
    ctx: &TreeContext,
    recipes_root: &Path,
    errors: &mut Vec<String>,
) -> Result<()> {
    match &ctx.track {
        None => {
            for recipe in discover_recipe_files(recipes_root)? {
                let text = fs::read_to_string(&recipe)?;
                if let Some((_, ver, _)) = text.lines().find_map(split_version_line)
                    && let Some((_, rev)) = ver.rsplit_once('-')
                    && rev.contains('.')
                    && rev
                        .split('.')
                        .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
                {
                    let display = recipe.strip_prefix(&ctx.root).unwrap_or(&recipe).display();
                    errors.push(format!(
                        "{display}: revision {rev} has a track suffix; main uses plain revisions"
                    ));
                }
            }
        }
        Some(track) => {
            let tag = format!("refs/tags/track/{track}");
            if !git_ref_exists(&ctx.root, &tag) {
                errors.push(format!(
                    "no tag track/{track} to compare the recipes with; fetch the tags"
                ));
                return Ok(());
            }
            let recipes_rel = ctx.config.recipes_dir.to_string_lossy();
            let diff_out = git_stdout(
                &ctx.root,
                &[
                    "diff",
                    "--name-only",
                    &format!("track/{track}"),
                    "--",
                    &recipes_rel,
                ],
            )?;
            let untracked_out = git_stdout(
                &ctx.root,
                &[
                    "ls-files",
                    "--others",
                    "--exclude-standard",
                    "--",
                    &recipes_rel,
                ],
            )?;
            let mut changed_dirs = BTreeSet::new();
            for line in diff_out.lines().chain(untracked_out.lines()) {
                if line.is_empty() || line.ends_with("/NOTES.md") {
                    continue;
                }
                let stripped = line
                    .strip_prefix(&*recipes_rel)
                    .and_then(|s| s.strip_prefix('/'))
                    .unwrap_or(line);
                if let Some((dir, _)) = stripped.rsplit_once('/') {
                    changed_dirs.insert(dir.to_owned());
                }
            }

            for dir in changed_dirs {
                let recipe = recipes_root.join(&dir).join("build.kdl");
                if !recipe.is_file() {
                    continue;
                }
                let text = fs::read_to_string(&recipe)?;
                let ver = text
                    .lines()
                    .find_map(split_version_line)
                    .map(|(_, v, _)| v)
                    .unwrap_or("");
                let rev = ver.rsplit_once('-').map_or("", |(_, r)| r);
                let parts: Vec<&str> = rev.split('.').collect();
                let all_digits = !parts.is_empty()
                    && parts
                        .iter()
                        .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
                if !(all_digits && parts.len() == 3 && parts[1] == track) {
                    let display = recipe.strip_prefix(&ctx.root).unwrap_or(&recipe).display();
                    errors.push(format!(
                        "{display}: changed since track/{track}, so its revision needs the suffix .{track}.N, not {ver} (cps tree bump)"
                    ));
                }
            }
        }
    }
    Ok(())
}

fn parse_schema_kind(text: &str) -> Option<String> {
    let first = text.lines().next()?;
    let rest = first.strip_prefix("schema-version 1 kind=\"")?;
    let end = rest.find('"')?;
    Some(rest[..end].to_owned())
}

fn has_placeholder_token(line: &str) -> bool {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'@' {
            let start = i + 1;
            let mut j = start;
            while j < bytes.len()
                && (bytes[j].is_ascii_uppercase() || bytes[j].is_ascii_digit() || bytes[j] == b'_')
            {
                j += 1;
            }
            if j > start && j < bytes.len() && bytes[j] == b'@' && bytes[start].is_ascii_uppercase()
            {
                let before_ok = i == 0 || matches!(bytes[i - 1], b'=' | b'"' | b' ' | b'\t');
                let after_ok =
                    j + 1 == bytes.len() || matches!(bytes[j + 1], b'"' | b' ' | b'\t' | b'\r');
                if before_ok && after_ok {
                    return true;
                }
            }
            i = j + 1;
        } else {
            i += 1;
        }
    }
    false
}

fn collect_kdl_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .with_context(|| format!("reading {}", dir.display()))?
        .collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let ft = entry.file_type()?;
        if ft.is_dir() {
            if !entry.file_name().to_string_lossy().starts_with('.') {
                collect_kdl_files(&path, out)?;
            }
        } else if ft.is_file() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".kdl") || name.ends_with(".kdl.in") {
                out.push(path);
            }
        }
    }
    Ok(())
}

/// True when `dir` is a Git repo with no uncommitted changes under `subpath` (or whole repo).
pub(crate) fn git_is_clean(dir: &Path, subpath: Option<&Path>) -> Result<bool> {
    let mut args = vec!["status", "--porcelain"];
    let sub_str;
    if let Some(sub) = subpath {
        sub_str = sub.to_string_lossy().into_owned();
        args.push("--");
        args.push(&sub_str);
    }
    let output = git_output(dir, &args)?;
    anyhow::ensure!(output.status.success(), "git status failed");
    Ok(output.stdout.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::TreeOverrides;
    use tempfile::TempDir;

    #[test]
    fn lint_catches_manifest_placeholder_and_track_violations() -> Result<()> {
        let dir = TempDir::new()?;
        let root = dir.path();
        fs::write(
            root.join("repo.kdl"),
            r#"schema-version 1 kind="recipe-tree"
tree publisher="demo-extra" {
    forbid-prefix "var"
}
"#,
        )?;
        let rec_dir = root.join("recipes/apps/ok");
        fs::create_dir_all(&rec_dir)?;
        fs::write(
            rec_dir.join("package.kdl"),
            "schema-version 1 kind=\"package-manifest\"\npackage \"apps/ok\" publisher=\"demo-extra\" summary=\"ok\" license=\"MIT\" homepage=\"https://example.org\" {\n    file \"usr/bin/ok\"\n}\n",
        )?;
        fs::write(
            rec_dir.join("build.kdl"),
            "schema-version 1 kind=\"build-recipe\"\nbuild architecture=\"x86_64\" epoch=1 {\n    version \"1.0.0-1\" upstream-version=\"1.0.0\"\n    manifest \"package.kdl\" sha256=\"0000000000000000000000000000000000000000000000000000000000000000\"\n    script \"\"\"\n    echo @IGNORED_INSIDE_SCRIPT@\n    \"\"\"\n}\n",
        )?;

        let ctx = TreeContext::load(Some(&root.join("repo.kdl")), &TreeOverrides::default())?;
        let errs = lint_tree(&ctx)?;
        assert!(errs.is_empty(), "unexpected lint errors: {errs:?}");

        let bad_dir = root.join("recipes/apps/bad");
        fs::create_dir_all(&bad_dir)?;
        fs::write(
            bad_dir.join("package.kdl"),
            "schema-version 1 kind=\"package-manifest\"\npackage \"apps/bad\" publisher=\"other\" summary=\"bad\" license=\"MIT\" homepage=\"https://example.org\" {\n    file \"var/lib/bad\"\n}\n",
        )?;
        fs::write(
            bad_dir.join("build.kdl"),
            "schema-version 1 kind=\"build-recipe\"\nbuild architecture=\"x86_64\" epoch=1 {\n    version \"1.0.0-1.2027.1\" upstream-version=\"1.0.0\"\n    manifest \"package.kdl\" sha256=\"@BAD@\"\n    script \"\"\"\n    true\n    \"\"\"\n}\n",
        )?;
        let errs = lint_tree(&ctx)?;
        let joined = errs.join("\n");
        for needle in [
            "publisher must be demo-extra",
            "never ship files under /var",
            "template placeholder",
            "has a track suffix; main uses plain revisions",
        ] {
            assert!(
                joined.contains(needle),
                "expected lint error containing {needle:?}, got:\n{joined}"
            );
        }
        Ok(())
    }
}
