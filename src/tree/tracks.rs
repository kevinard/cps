//! Release track minting and trust-root catalog re-signing.

use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

use anyhow::{Context, Result, ensure};

use crate::{
    branch_catalog,
    model::Track,
    resign_catalog,
    tree::{
        TreeContext, acquire_lock, discover_recipe_files, git_ref_exists, git_stdout,
        hardlink_dir_all, lint::git_is_clean, read_current_opt, sha256_file, write_published_tsv,
    },
};

/// Start a numeric release track `NAME` from the rolling catalog, creating
/// `.cache/tracks/<NAME>/`, Git tag `track/<NAME>`, and branch `release/<NAME>`.
/// Pushes nothing.
pub(crate) fn mint_track(ctx: &TreeContext, name: &str) -> Result<()> {
    ensure!(
        !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit()),
        "track name must be numeric (for example 2027), not {name:?}"
    );
    ensure!(
        ctx.track.is_none(),
        "mint from a checkout of main, not from track {}",
        ctx.track.as_deref().unwrap_or("")
    );

    let rolling = ctx.cache.join("rolling");
    let dest = ctx.cache.join("tracks").join(name);
    let rolling_repo = rolling.join("repo");
    ensure!(
        rolling_repo.join("current").is_file(),
        "rolling {} has no catalog yet; run cps tree build first",
        ctx.config.publisher
    );
    ensure!(!dest.exists(), "{} already exists", dest.display());
    ensure!(
        !git_ref_exists(&ctx.root, &format!("refs/tags/track/{name}")),
        "tag track/{name} already exists"
    );
    ensure!(
        !git_ref_exists(&ctx.root, &format!("refs/heads/release/{name}")),
        "branch release/{name} already exists"
    );
    ensure!(
        git_is_clean(&ctx.root, Some(&ctx.config.recipes_dir))?,
        "commit or discard the changes in {} first",
        ctx.config.recipes_dir.display()
    );

    let _lock = acquire_lock(&rolling.join("publish.lock"), false).with_context(|| {
        format!(
            "{} is publishing; mint once the build finishes",
            ctx.config.publisher
        )
    })?;
    let catalog =
        read_current_opt(&rolling_repo)?.context("rolling repo has no current catalog")?;

    let recipes_root = ctx.recipes_root();
    let mut unbuilt = Vec::new();
    for recipe in discover_recipe_files(&recipes_root)? {
        if recipe.extension().is_some_and(|e| e == "in") {
            continue;
        }
        let rel = recipe
            .parent()
            .unwrap_or(Path::new(""))
            .strip_prefix(&recipes_root)
            .unwrap_or(Path::new(""))
            .to_string_lossy()
            .into_owned();
        let slug = rel.replace('/', "-");
        let pub_stamp = rolling.join("bundles").join(format!("{slug}.published"));
        let rec_stamp = rolling.join("bundles").join(format!("{slug}.recipe"));
        let ok = pub_stamp.is_file()
            && rec_stamp.is_file()
            && fs::read_to_string(&rec_stamp)
                .map(|s| s.trim() == sha256_file(&recipe).unwrap_or_default())
                .unwrap_or(false);
        if !ok {
            unbuilt.push(rel);
        }
    }
    ensure!(
        unbuilt.is_empty(),
        "{} has not published these recipes as HEAD has them: {}",
        ctx.config.publisher,
        unbuilt.join(" ")
    );

    fs::create_dir_all(&dest)?;
    let track: Track = name.parse()?;
    let key = ctx.publisher_key_path();
    branch_catalog(&rolling_repo, &dest.join("repo"), &key, &catalog, &track)?;
    for name_f in ["publish-policy.kdl", "builder-public.der"] {
        let src = rolling_repo.join(name_f);
        if src.is_file() {
            fs::copy(&src, dest.join("repo").join(name_f))?;
        }
    }
    hardlink_dir_all(&rolling.join("bundles"), &dest.join("bundles"))?;
    write_published_tsv(&dest)?;

    git_stdout(
        &ctx.root,
        &[
            "tag",
            "-a",
            &format!("track/{name}"),
            "-m",
            &format!(
                "Track {name} from {} catalog {catalog}",
                ctx.config.publisher
            ),
        ],
    )?;

    let tmp = tempfile::tempdir()?;
    let index = tmp.path().join("index");
    git_with_index(
        &ctx.root,
        &index,
        &["read-tree", &format!("track/{name}^{{tree}}")],
    )?;
    let blob = git_hash_object(&ctx.root, &format!("{name}\n"))?;
    git_with_index(
        &ctx.root,
        &index,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("100644,{blob},TRACK"),
        ],
    )?;
    let tree = git_with_index(&ctx.root, &index, &["write-tree"])?;
    let parent = git_stdout(
        &ctx.root,
        &["rev-parse", &format!("track/{name}^{{commit}}")],
    )?;
    let commit = git_stdout(
        &ctx.root,
        &[
            "commit-tree",
            tree.trim(),
            "-p",
            parent.trim(),
            "-m",
            &format!("Start release track {name}"),
        ],
    )?;
    git_stdout(
        &ctx.root,
        &["branch", &format!("release/{name}"), commit.trim()],
    )?;
    eprintln!(
        "==> minted track {name} from {} catalog {catalog}",
        ctx.config.publisher
    );
    Ok(())
}

/// Propagate newer trust root files from `source_repo` (default: this repo's
/// rolling repository) into the active track repository and re-sign its catalog.
pub(crate) fn resign_track(ctx: &TreeContext, source_repo: Option<&Path>) -> Result<String> {
    let track = ctx
        .track
        .as_deref()
        .context("resign must be run from a track checkout with a TRACK file")?;
    let repo = ctx.repo_dir();
    let base = read_current_opt(&repo)?
        .with_context(|| format!("no published catalog at {}", repo.display()))?;

    let default_src = ctx.cache.join("rolling/repo");
    let src_repo = source_repo.unwrap_or(&default_src);
    let src_trust = src_repo.join("trust");
    ensure!(
        src_trust.is_dir(),
        "no source trust directory at {}",
        src_trust.display()
    );
    let key = ctx.publisher_key_path();
    ensure!(key.is_file(), "no signing key at {}", key.display());

    let dst_trust = repo.join("trust");
    fs::create_dir_all(&dst_trust)?;
    for entry in fs::read_dir(&src_trust)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "json") {
            let dest = dst_trust.join(entry.file_name());
            if !dest.exists() {
                fs::copy(&path, &dest)?;
            }
        }
    }

    let keys = vec![key];
    let next = resign_catalog(&repo, &ctx.config.publisher, &keys, &base)?;
    eprintln!("==> re-signed track {track} catalog (was {base}, now {next})");
    Ok(next)
}

fn git_with_index(dir: &Path, index: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .env("GIT_INDEX_FILE", index)
        .args(args)
        .output()
        .with_context(|| format!("running git {}", args.join(" ")))?;
    ensure!(
        output.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn git_hash_object(dir: &Path, data: &str) -> Result<String> {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["hash-object", "-w", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(data.as_bytes())?;
    }
    let out = child.wait_with_output()?;
    ensure!(out.status.success(), "git hash-object failed");
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}
