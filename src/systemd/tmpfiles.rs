use std::collections::BTreeMap;
use std::fs;

use anyhow::{Context, Result, bail, ensure};
use rustix::io::Errno;

use crate::image::root::Root;

/// Accept only rules that create missing paths: directories, files,
/// symlinks, and copies, such as a copy of `/usr/share/factory/var/...` that
/// seeds the shared `/var`. See [`TmpfilesRule`] for the grammar.
pub(crate) fn validate_tmpfiles(bytes: &[u8]) -> Result<()> {
    for (index, line) in std::str::from_utf8(bytes)?.lines().enumerate() {
        TmpfilesRule::parse(line).with_context(|| format!("tmpfiles line {}", index + 1))?;
    }
    Ok(())
}

/// systemd's directory specifiers, as a system-mode run expands them.
const DIRECTORY_SPECIFIERS: [(&str, &str); 7] = [
    ("%S", "/var/lib"),
    ("%C", "/var/cache"),
    ("%L", "/var/log"),
    ("%t", "/run"),
    ("%T", "/tmp"),
    ("%V", "/var/tmp"),
    ("%h", "/root"),
];

/// One tmpfiles.d line in the strict subset CPS accepts, so that it knows
/// exactly where `systemd-tmpfiles` writes:
///
/// - only `d`, `f`, `L` and `C` rules, with an optional `!`;
/// - no quotes or escapes in any field;
/// - an absolute path without `.` or `..`, whose only specifier is a leading
///   directory specifier such as `%S`, which CPS expands;
/// - an `L` target and a `C` source without specifiers, and a `C` source
///   that is absolute.
///
/// CPS hands `systemd-tmpfiles` the [`canonical`](Self::canonical) line, so
/// the tool sees the path that CPS resolved, not the original text.
#[derive(Debug, PartialEq)]
struct TmpfilesRule {
    kind: String,
    path: String,
    mode: String,
    user: String,
    group: String,
    age: String,
    /// The symlink target of `L`, the source of `C`, or the contents of `f`.
    argument: Option<String>,
}

impl TmpfilesRule {
    /// Parse one line, or `None` for a blank line or a comment.
    fn parse(line: &str) -> Result<Option<Self>> {
        let text = line.trim_start_matches([' ', '\t']);
        if text.is_empty() || text.starts_with('#') {
            return Ok(None);
        }
        ensure!(
            !line.contains(['"', '\'', '\\']),
            "quoted or escaped fields are not supported"
        );
        let mut rest = text;
        let mut field = || {
            rest = rest.trim_start_matches([' ', '\t']);
            let end = rest.find([' ', '\t']).unwrap_or(rest.len());
            let (value, after) = rest.split_at(end);
            rest = after;
            (!value.is_empty()).then(|| value.to_owned())
        };
        let kind = field().context("missing rule type")?;
        ensure!(
            matches!(
                kind.as_str(),
                "d" | "f" | "L" | "C" | "d!" | "f!" | "L!" | "C!"
            ),
            "unsupported offline rule {kind:?}; use d, f, L, or C"
        );
        let path = field().context("missing path")?;
        let mut optional = || field().unwrap_or_else(|| "-".to_owned());
        let (mode, user, group, age) = (optional(), optional(), optional(), optional());
        let argument =
            Some(rest.trim().to_owned()).filter(|value| !value.is_empty() && value != "-");

        let path = match DIRECTORY_SPECIFIERS
            .iter()
            .find(|(specifier, _)| path == *specifier || path.starts_with(&format!("{specifier}/")))
        {
            Some((specifier, directory)) => format!("{directory}{}", &path[specifier.len()..]),
            None => path,
        };
        ensure!(
            path.starts_with('/')
                && !path.contains('%')
                && path
                    .split('/')
                    .skip(1)
                    .all(|part| !matches!(part, "." | "..")),
            "path {path:?} must be absolute, without . or .., and use only a leading directory \
             specifier such as %S"
        );
        if kind.starts_with(['L', 'C'])
            && let Some(argument) = &argument
        {
            ensure!(
                !argument.contains('%'),
                "the {} {argument:?} cannot use specifiers",
                if kind.starts_with('L') {
                    "symlink target"
                } else {
                    "copy source"
                }
            );
            ensure!(
                kind.starts_with('L')
                    || (argument.starts_with('/') && argument.split('/').all(|part| part != "..")),
                "the copy source {argument:?} must be an absolute path without .."
            );
        }
        Ok(Some(Self {
            kind,
            path,
            mode,
            user,
            group,
            age,
            argument,
        }))
    }

    /// The line `systemd-tmpfiles` runs, with the expanded path.
    fn canonical(&self) -> String {
        let mut line = [
            &self.kind,
            &self.path,
            &self.mode,
            &self.user,
            &self.group,
            &self.age,
        ]
        .map(String::as_str)
        .join(" ");
        if let Some(argument) = &self.argument {
            line.push(' ');
            line.push_str(argument);
        }
        line
    }
}

/// The root-relative trees that tmpfiles does not write beneath, as `run`
/// excludes them: the CPS image state, the kernel file systems, and for an
/// inactive root, `-E`'s /run and the shared /var.
pub(super) fn tmpfiles_exclusions(live: bool) -> Vec<&'static str> {
    let mut excluded = vec![crate::image::STATE_DIRECTORY, "dev", "proc", "sys"];
    if !live {
        excluded.extend(["run", crate::image::VAR_DIRECTORY]);
    }
    excluded
}

fn beneath(path: &[String], prefix: &str) -> bool {
    let prefix = prefix.split('/').collect::<Vec<_>>();
    path.len() >= prefix.len() && path.iter().zip(&prefix).all(|(part, want)| part == want)
}

/// Where a tmpfiles path lands in the root. `systemd-tmpfiles --root` follows
/// the root's symlinks, with absolute targets taken from the root, so a rule
/// for `/lib/sysimage/cps/x` or for `/srv/x`, when `/srv` links to `/var/srv`,
/// writes beneath a prefix that its text does not name. `links` holds the
/// symlinks that earlier rules of the same run create. The path has no
/// specifiers left; [`TmpfilesRule::parse`] expanded or refused them.
fn resolve_tmpfiles_path(
    root: &fs::File,
    path: &str,
    follow_last: bool,
    links: &BTreeMap<Vec<String>, String>,
) -> Result<Vec<String>> {
    let mut parts = path
        .split('/')
        .map(str::to_owned)
        .collect::<std::collections::VecDeque<_>>();
    let mut resolved = Vec::<String>::new();
    let mut hops = 0;
    while let Some(part) = parts.pop_front() {
        match part.as_str() {
            "" | "." => continue,
            ".." => {
                resolved.pop();
                continue;
            }
            _ => {}
        }
        resolved.push(part);
        if parts.is_empty() && !follow_last {
            break;
        }
        let target = match links.get(&resolved) {
            Some(target) => Some(target.clone()),
            None => {
                let relative = resolved.join("/");
                match rustix::fs::statat(root, &relative, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
                    Ok(info) if rustix::fs::FileType::from_raw_mode(info.st_mode).is_symlink() => {
                        let target = rustix::fs::readlinkat(root, &relative, Vec::new())?;
                        Some(target.into_string().context("non-UTF-8 symlink target")?)
                    }
                    Ok(_) | Err(Errno::NOENT | Errno::NOTDIR) => None,
                    Err(error) => {
                        return Err(error).with_context(|| format!("inspecting /{relative}"));
                    }
                }
            }
        };
        if let Some(target) = target {
            hops += 1;
            ensure!(
                hops <= 40,
                "too many symlinks resolving tmpfiles path {path}"
            );
            resolved.pop();
            if target.starts_with('/') {
                resolved.clear();
            }
            for part in target.rsplit('/') {
                parts.push_front(part.to_owned());
            }
        }
    }
    Ok(resolved)
}

/// Parse tmpfiles configurations into rules, resolve each to where it
/// writes, and drop the rules that write beneath an excluded tree. Their text
/// may name another path, so each one is resolved in the root first. Like
/// the exclusions of `systemd-tmpfiles` itself, a dropped rule is not an
/// error: systemd-tmpfiles-setup.service creates the /var paths at boot.
fn resolve_tmpfiles(
    root: &Root,
    rules: &str,
    live: bool,
) -> Result<Vec<(TmpfilesRule, Vec<String>)>> {
    let root = root.as_file();
    let excluded = tmpfiles_exclusions(live);
    let is_excluded = |path: &[String]| excluded.iter().any(|prefix| beneath(path, prefix));
    let parsed = rules
        .lines()
        .filter_map(|line| TmpfilesRule::parse(line).transpose())
        .collect::<Result<Vec<_>>>()?;

    // The symlinks that these rules create, as later rules traverse them.
    let mut links = BTreeMap::new();
    for rule in parsed.iter().filter(|rule| rule.kind.starts_with('L')) {
        let location = resolve_tmpfiles_path(root, &rule.path, false, &links)?;
        if !is_excluded(&location) {
            let target = rule
                .argument
                .clone()
                .unwrap_or_else(|| format!("/usr/share/factory{}", rule.path));
            links.insert(location, target);
        }
    }

    let mut copies = Vec::new();
    let mut kept = Vec::new();
    for rule in parsed {
        let location =
            resolve_tmpfiles_path(root, &rule.path, !rule.kind.starts_with('L'), &links)?;
        if is_excluded(&location) {
            continue;
        }
        if rule.kind.starts_with('C')
            && rustix::fs::statat(
                root,
                location.join("/"),
                rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
            )
            .is_err()
        {
            copies.push((location.clone(), rule.path.clone()));
        }
        kept.push((rule, location));
    }
    for (_, location) in &kept {
        if let Some((_, copy)) = copies
            .iter()
            .find(|(copy, _)| location.len() > copy.len() && beneath(location, &copy.join("/")))
        {
            bail!(
                "tmpfiles rule for /{} lies inside the tree that the rule for {copy} copies; \
                 CPS cannot tell where it writes. Ship the path in the copied tree instead",
                location.join("/")
            );
        }
    }
    Ok(kept)
}

/// The canonical lines of the tmpfiles rules that do not write beneath an
/// excluded tree: what `systemd-tmpfiles` runs.
pub(super) fn filter_tmpfiles(root: &Root, rules: &str, live: bool) -> Result<String> {
    let mut output = String::new();
    for (rule, _) in resolve_tmpfiles(root, rules, live)? {
        output.push_str(&rule.canonical());
        output.push('\n');
    }
    Ok(output)
}

/// The rule types and resolved locations of the kept tmpfiles rules.
pub(super) fn tmpfiles_locations(
    root: &Root,
    rules: &str,
    live: bool,
) -> Result<Vec<(String, Vec<String>)>> {
    Ok(resolve_tmpfiles(root, rules, live)?
        .into_iter()
        .map(|(rule, location)| (rule.kind, location))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn tmpfiles_rules_cannot_reach_excluded_trees_through_symlinks() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let top = dir.path();
        fs::create_dir_all(top.join("usr/lib/sysimage/cps"))?;
        fs::create_dir_all(top.join("usr/share/factory"))?;
        fs::create_dir_all(top.join("var"))?;
        fs::create_dir_all(top.join("etc"))?;
        std::os::unix::fs::symlink("usr/lib", top.join("lib"))?;
        std::os::unix::fs::symlink("var/srv", top.join("srv"))?;
        std::os::unix::fs::symlink("/var/opt", top.join("opt"))?;
        std::os::unix::fs::symlink("../var/log/app.log", top.join("etc/app.log"))?;
        let root = Root::open(top)?;
        let rules = "# kept\n\
            d /etc/example 0755 - - -\n\
            L /etc/app.log - - - - /var/log/app.log\n\
            L /etc/cache - - - - /var/cache\n\
            d /var/lib/example 0755 - - -\n\
            d /lib/sysimage/cps/stage 0755 - - -\n\
            d /srv/www 0755 - - -\n\
            d /opt/app 0755 - - -\n\
            f /etc/app.log 0644 - - -\n\
            d /etc/cache/app 0755 - - -\n\
            d %S/app 0755 - - -\n";
        let kept = filter_tmpfiles(&root, rules, false)?;
        assert_eq!(
            kept,
            "d /etc/example 0755 - - -\nL /etc/app.log - - - - /var/log/app.log\n\
             L /etc/cache - - - - /var/cache\n"
        );

        // A running root keeps /var, and still never writes the CPS state.
        let kept = filter_tmpfiles(&root, rules, true)?;
        assert!(kept.contains("d /srv/www") && kept.contains("d /etc/cache/app"));
        assert!(!kept.contains("sysimage"));

        // A copy that creates a tree hides where the paths inside it lead.
        let error =
            filter_tmpfiles(&root, "C /etc/tree\nd /etc/tree/sub 0755 - - -\n", false).unwrap_err();
        assert!(error.to_string().contains("inside the tree"), "{error}");
        fs::create_dir(top.join("etc/tree"))?;
        filter_tmpfiles(&root, "C /etc/tree\nd /etc/tree/sub 0755 - - -\n", false)?;
        Ok(())
    }

    #[test]
    fn tmpfiles_paths_must_be_plain() {
        for rule in [
            "d /etc/../var/x 0755",
            "d /etc/./x 0755",
            "d etc/x 0755",
            "d \"/etc/a b\" 0755",
            "d /etc/a\\x20b 0755",
            "d",
            "d /etc/%m 0755",
            "d %S%m 0755",
            "L /etc/x - - - - %S/y",
            "C /etc/x - - - - ../y",
            "C /etc/x - - - - /usr/../etc",
        ] {
            assert!(super::validate_tmpfiles(rule.as_bytes()).is_err(), "{rule}");
        }
        super::validate_tmpfiles(b"d %S/app 0755\nL /etc/x - - - - ../y\n").unwrap();
        let rule = super::TmpfilesRule::parse("d\t%S/app   0755")
            .unwrap()
            .unwrap();
        assert_eq!(rule.canonical(), "d /var/lib/app 0755 - - -");
    }

    #[test]
    fn tmpfiles_accepts_only_creation_rules() {
        super::validate_tmpfiles(
            b"# state\nd /var/lib/example 0750 example example -\nf /etc/example.conf 0644\n\
              L /etc/example - - - - /usr/lib/example\nC /var/lib/example/seed.db\nd! /run/x\n",
        )
        .unwrap();
        for rule in [
            "z /var/lib/example",
            "R /var/lib",
            "C+ /var/lib/example",
            "x /tmp/*",
        ] {
            let error = super::validate_tmpfiles(rule.as_bytes()).unwrap_err();
            assert!(format!("{error:#}").contains("use d, f, L, or C"), "{rule}");
        }
    }
}
