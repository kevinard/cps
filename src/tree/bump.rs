//! Revision bumping and newest-first track ordering checks using CPS's real
//! [`Version::semantic`] comparator.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};

use crate::{
    model::Version,
    tree::{TreeContext, published_packages},
};

/// Bump the revision of one recipe file (or recipe directory / `CATEGORY/NAME`)
/// for rolling `main` or the active numeric release track in `TRACK`.
pub(crate) fn bump_recipe(ctx: &TreeContext, target: &Path) -> Result<String> {
    let recipe_path = resolve_recipe_path(ctx, target)?;
    let text = fs::read_to_string(&recipe_path)
        .with_context(|| format!("reading {}", recipe_path.display()))?;
    let (updated, new_version) = bump_recipe_text(&text, ctx.track.as_deref(), &recipe_path)?;
    fs::write(&recipe_path, updated)
        .with_context(|| format!("writing {}", recipe_path.display()))?;
    Ok(new_version)
}

/// Resolve a user-supplied recipe argument (`CATEGORY/NAME`, directory, or `build.kdl`).
pub(crate) fn resolve_recipe_path(ctx: &TreeContext, target: &Path) -> Result<PathBuf> {
    let candidates = [
        target.to_path_buf(),
        target.join("build.kdl"),
        ctx.root.join(target),
        ctx.root.join(target).join("build.kdl"),
        ctx.recipes_root().join(target).join("build.kdl"),
    ];
    for candidate in candidates {
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    bail!("no build recipe found for {}", target.display())
}

fn bump_recipe_text(text: &str, track: Option<&str>, label: &Path) -> Result<(String, String)> {
    let mut found: Option<String> = None;
    let mut out = String::with_capacity(text.len() + 16);
    for line in text.split_inclusive('\n') {
        if found.is_none()
            && let Some((prefix, current, suffix)) = split_version_line(line)
        {
            let next = compute_bumped_version(current, track, label)?;
            out.push_str(prefix);
            out.push_str(&next);
            out.push_str(suffix);
            found = Some(next);
            continue;
        }
        out.push_str(line);
    }
    let version = found.with_context(|| {
        format!(
            "{}: no version node with a numeric revision",
            label.display()
        )
    })?;
    Ok((out, version))
}

/// Match an indented `version "VALUE"` line and split into `(before_val, val, after_val)`.
pub(crate) fn split_version_line(line: &str) -> Option<(&str, &str, &str)> {
    let trimmed = line.trim_start();
    let rest = trimmed.strip_prefix("version \"")?;
    let val_start = line.len() - rest.len();
    let end_rel = rest.find('"')?;
    let val = &rest[..end_rel];
    Some((&line[..val_start], val, &line[val_start + end_rel..]))
}

fn compute_bumped_version(current: &str, track: Option<&str>, label: &Path) -> Result<String> {
    let _: Version = current
        .parse()
        .with_context(|| format!("{}: invalid version {current:?}", label.display()))?;
    let (upstream, revision) = current.rsplit_once('-').with_context(|| {
        format!(
            "{}: version {current:?} has no numeric revision",
            label.display()
        )
    })?;
    let parts: Vec<&str> = revision.split('.').collect();
    ensure!(
        !parts.is_empty()
            && parts
                .iter()
                .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())),
        "{}: version {current:?} has no numeric revision",
        label.display()
    );

    let next_rev = match track {
        None => {
            ensure!(
                parts.len() == 1,
                "{}: revision {revision} has the suffix of another track than main",
                label.display()
            );
            let n: u64 = parts[0].parse()?;
            (n + 1).to_string()
        }
        Some(name) => match parts.as_slice() {
            [base] => format!("{base}.{name}.1"),
            [base, t, n] if *t == name => {
                let next = n.parse::<u64>()? + 1;
                format!("{base}.{name}.{next}")
            }
            _ => bail!(
                "{}: revision {revision} has the suffix of another track than track {name}",
                label.display()
            ),
        },
    };
    let next = format!("{upstream}-{next_rev}");
    let _: Version = next.parse()?;
    Ok(next)
}

/// Check that every repository in `newer_repos` that publishes a package
/// produced by `recipe_path` publishes it at a strictly higher [`Version::semantic`]
/// than `recipe_path`'s version.
pub(crate) fn check_newest_first(
    recipe_path: &Path,
    newer_repos: &[PathBuf],
) -> Result<Vec<String>> {
    let text = fs::read_to_string(recipe_path)
        .with_context(|| format!("reading {}", recipe_path.display()))?;
    let (_, ver_str, _) = text
        .lines()
        .find_map(split_version_line)
        .with_context(|| format!("{}: no version node", recipe_path.display()))?;
    let version: Version = ver_str
        .parse()
        .with_context(|| format!("{}: invalid version {ver_str:?}", recipe_path.display()))?;

    let dir = recipe_path.parent().unwrap_or(Path::new("."));
    let mut names = BTreeSet::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("manifest \"")
            && let Some(end) = rest.find('"')
        {
            let mpath = dir.join(&rest[..end]);
            let mtext = fs::read_to_string(&mpath)
                .with_context(|| format!("reading {}", mpath.display()))?;
            for mline in mtext.lines() {
                if let Some(p_rest) = mline.trim().strip_prefix("package \"")
                    && let Some(p_end) = p_rest.find('"')
                {
                    names.insert(p_rest[..p_end].to_owned());
                    break;
                }
            }
        }
    }

    let mut problems = Vec::new();
    for repo in newer_repos {
        if !repo.join("current").is_file() {
            problems.push(format!(
                "{} has no catalog; a newer track must be built on this machine",
                repo.display()
            ));
            continue;
        }
        let mut newest: BTreeMap<String, Version> = BTreeMap::new();
        for (pkg, other_str) in published_packages(repo)? {
            if !names.contains(&pkg) {
                continue;
            }
            let Ok(other) = other_str.parse::<Version>() else {
                continue;
            };
            let replace = newest
                .get(&pkg)
                .is_none_or(|cur| other.semantic() > cur.semantic());
            if replace {
                newest.insert(pkg, other);
            }
        }
        for (pkg, latest) in newest {
            if latest.semantic() <= version.semantic() {
                problems.push(format!(
                    "{pkg} {version} is not older than {latest} in {}",
                    repo.display()
                ));
            }
        }
    }
    Ok(problems)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bumps_main_and_track_revisions_in_place() -> Result<()> {
        let sample = "schema-version 1 kind=\"build-recipe\"\nbuild architecture=\"x86_64\" epoch=1 {\n    version \"1.4.0-2\" upstream-version=\"1.4.0\"\n}\n";
        let path = Path::new("recipes/apps/foo/build.kdl");

        let (out, ver) = bump_recipe_text(sample, None, path)?;
        assert_eq!(ver, "1.4.0-3");
        assert!(out.contains("version \"1.4.0-3\" upstream-version=\"1.4.0\""));

        let (out1, v1) = bump_recipe_text(sample, Some("2027"), path)?;
        assert_eq!(v1, "1.4.0-2.2027.1");
        let (_, v2) = bump_recipe_text(&out1, Some("2027"), path)?;
        assert_eq!(v2, "1.4.0-2.2027.2");

        // Another track rejects a 2027 suffix; main rejects a dotted suffix.
        assert!(bump_recipe_text(&out1, Some("2029"), path).is_err());
        assert!(bump_recipe_text(&out1, None, path).is_err());
        Ok(())
    }

    #[test]
    fn newest_first_enforces_semantic_ordering_against_newer_repos() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let rec_dir = dir.path().join("recipes/apps/tool");
        fs::create_dir_all(&rec_dir)?;
        fs::write(
            rec_dir.join("package.kdl"),
            "schema-version 1 kind=\"package-manifest\"\npackage \"apps/tool\" publisher=\"demo\" summary=\"tool\" license=\"MIT\" homepage=\"https://example.org\" {}\n",
        )?;
        let recipe = rec_dir.join("build.kdl");
        fs::write(
            &recipe,
            "schema-version 1 kind=\"build-recipe\"\nbuild architecture=\"x86_64\" epoch=1 {\n    version \"1.4.0-2.2027.1\" upstream-version=\"1.4.0\"\n    manifest \"package.kdl\" sha256=\"0000000000000000000000000000000000000000000000000000000000000000\"\n}\n",
        )?;

        let repo_newer = dir.path().join("rolling");
        fs::create_dir_all(repo_newer.join("manifests"))?;
        fs::write(repo_newer.join("current"), "deadbeef\n")?;
        fs::write(
            repo_newer.join("manifests/m1"),
            "schema-version 1 kind=\"package-manifest\"\npackage \"apps/tool\" publisher=\"demo\" version=\"1.4.0-3\" summary=\"tool\" license=\"MIT\" homepage=\"https://example.org\" {}\n",
        )?;
        assert!(check_newest_first(&recipe, std::slice::from_ref(&repo_newer))?.is_empty());

        let repo_stale = dir.path().join("stale");
        fs::create_dir_all(repo_stale.join("manifests"))?;
        fs::write(repo_stale.join("current"), "deadbeef\n")?;
        fs::write(
            repo_stale.join("manifests/m1"),
            "schema-version 1 kind=\"package-manifest\"\npackage \"apps/tool\" publisher=\"demo\" version=\"1.4.0-2\" summary=\"tool\" license=\"MIT\" homepage=\"https://example.org\" {}\n",
        )?;
        let problems = check_newest_first(&recipe, &[repo_stale])?;
        assert_eq!(problems.len(), 1);
        assert!(problems[0].contains("is not older than 1.4.0-2"));
        Ok(())
    }
}
