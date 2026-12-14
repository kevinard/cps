//! SELinux file labels from an image's own policy.
//!
//! A policy decides each path's context in its `file_contexts` files, not in
//! package manifests, so labels follow the policy installed in the image and
//! its local `semanage fcontext` overrides. CPS reads the policy that the
//! image's `etc/selinux/config` selects and writes `security.selinux` on each
//! object before it publishes it. Writing the attribute does not enable
//! SELinux: a kernel without it in `lsm=` stores the label like any other.
//!
//! Matching follows libselinux: each specification is an anchored regular
//! expression with an optional file type. Exact paths take priority over
//! expressions, and otherwise the last matching specification wins, so
//! `file_contexts.local` overrides the distribution's file.

use std::io::Read;

use anyhow::{Context, Result, bail, ensure};
use regex_automata::meta::Regex;
use rustix::io::Errno;

use crate::image::root::Root;

/// The extended attribute that holds a file's SELinux context.
#[cfg(not(test))]
pub(crate) const ATTRIBUTE: &str = "security.selinux";
/// Tests label through a `user.` attribute, which needs no privileges, so
/// they cover labeling without running as root.
#[cfg(test)]
pub(crate) const ATTRIBUTE: &str = "user.cps.test-selinux";

/// Whether this process may write labels. Writing `security.*` attributes
/// takes CAP_SYS_ADMIN, so only root labels.
pub(crate) fn can_label() -> bool {
    cfg!(test) || rustix::process::geteuid().is_root()
}

/// The largest policy file CPS reads.
const FILE_LIMIT: u64 = 64 << 20;

/// The kind of object a label is for, as `file_contexts` types name them.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Kind {
    File,
    Dir,
    Symlink,
    /// A device, socket, or FIFO, which CPS never writes.
    Other,
}

#[derive(Debug)]
struct Spec {
    /// The literal start of every path that the expression matches.
    prefix: String,
    regex: Regex,
    kind: Option<Kind>,
    /// `None` for `<<none>>`, which leaves matching paths unlabeled.
    context: Option<String>,
}

/// The file contexts of one policy.
#[derive(Debug)]
pub(crate) struct Labels {
    /// In lookup priority order, lowest first.
    specs: Vec<Spec>,
    /// Path prefix substitutions: local ones, then the distribution's.
    subs: [Vec<(String, String)>; 2],
}

impl Labels {
    /// The labels of the policy that `etc/selinux/config` selects in `root`,
    /// or `None` when the image has no SELinux policy.
    pub(crate) fn load(root: &Root) -> Result<Option<Self>> {
        let Some(config) = read_optional(root, "etc/selinux/config")? else {
            return Ok(None);
        };
        let Some(policy) = config.lines().find_map(|line| {
            let value = line.trim().strip_prefix("SELINUXTYPE=")?;
            Some(value.trim().trim_matches('"'))
        }) else {
            return Ok(None);
        };
        ensure!(
            !policy.is_empty()
                && policy
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
                && policy != "."
                && policy != "..",
            "invalid SELINUXTYPE {policy:?} in etc/selinux/config"
        );
        let directory = format!("etc/selinux/{policy}/contexts/files");
        let mut text = Vec::new();
        for name in [
            "file_contexts",
            "file_contexts.homedirs",
            "file_contexts.local",
        ] {
            let path = format!("{directory}/{name}");
            match read_optional(root, &path)? {
                Some(contents) => text.push((path, contents)),
                None if name == "file_contexts" => return Ok(None),
                None => {}
            }
        }
        let mut subs = [Vec::new(), Vec::new()];
        for (index, name) in ["file_contexts.subs", "file_contexts.subs_dist"]
            .into_iter()
            .enumerate()
        {
            let path = format!("{directory}/{name}");
            if let Some(contents) = read_optional(root, &path)? {
                subs[index] = parse_subs(&contents).with_context(|| format!("reading {path}"))?;
            }
        }
        let mut labels = Self::parse(
            text.iter()
                .map(|(path, text)| (path.as_str(), text.as_str())),
        )?;
        labels.subs = subs;
        Ok(Some(labels))
    }

    /// Parse `file_contexts` files, later files overriding earlier ones.
    fn parse<'a>(files: impl IntoIterator<Item = (&'a str, &'a str)>) -> Result<Self> {
        let mut exact = Vec::new();
        let mut expressions = Vec::new();
        for (file, text) in files {
            for (number, line) in text.lines().enumerate() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                let (spec, literal) =
                    parse_spec(line).with_context(|| format!("{file} line {}", number + 1))?;
                if literal {
                    exact.push(spec);
                } else {
                    expressions.push(spec);
                }
            }
        }
        // libselinux moves exact paths after expressions, keeping the order
        // within each, and the last match wins.
        expressions.extend(exact);
        Ok(Self {
            specs: expressions,
            subs: [Vec::new(), Vec::new()],
        })
    }

    /// The context of the image path `path` (relative to the image root) for
    /// an object of `kind`, if the policy labels it.
    pub(crate) fn lookup(&self, path: &str, kind: Kind) -> Option<&str> {
        let mut path = format!("/{path}");
        for subs in &self.subs {
            if let Some((from, to)) = subs.iter().find(|(from, _)| {
                path.strip_prefix(from.as_str())
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            }) {
                path = format!("{to}{}", &path[from.len()..]);
            }
        }
        self.specs
            .iter()
            .rev()
            .find(|spec| {
                spec.kind.is_none_or(|expected| expected == kind)
                    && path.starts_with(&spec.prefix)
                    && spec.regex.is_match(&path)
            })
            .and_then(|spec| spec.context.as_deref())
    }
}

/// Parse one `REGEX [TYPE] CONTEXT` line, and whether its path is literal.
fn parse_spec(line: &str) -> Result<(Spec, bool)> {
    let fields: Vec<_> = line.split_whitespace().collect();
    let (pattern, kind, context) = match fields[..] {
        [pattern, context] => (pattern, None, context),
        [pattern, kind, context] => (pattern, Some(kind), context),
        _ => bail!("expected REGEX [TYPE] CONTEXT"),
    };
    let kind = match kind {
        None => None,
        Some("--") => Some(Kind::File),
        Some("-d") => Some(Kind::Dir),
        Some("-l") => Some(Kind::Symlink),
        Some("-c" | "-b" | "-s" | "-p") => Some(Kind::Other),
        Some(other) => bail!("unknown file type {other}"),
    };
    let context = match context {
        "<<none>>" => None,
        context => {
            ensure!(
                context.split(':').count() >= 4 && !context.contains('\0'),
                "invalid context {context:?}"
            );
            Some(context.to_owned())
        }
    };
    let regex = Regex::new(&format!("^(?:{pattern})$"))
        .with_context(|| format!("invalid expression {pattern:?}"))?;
    let (prefix, literal) = literal_prefix(pattern);
    Ok((
        Spec {
            prefix,
            regex,
            kind,
            context,
        },
        literal,
    ))
}

/// The literal text that every match of `pattern` starts with, and whether
/// the whole pattern is literal (libselinux's test for an exact path).
fn literal_prefix(pattern: &str) -> (String, bool) {
    // Alternation outside a group can start anywhere.
    if top_level_alternation(pattern) {
        return (String::new(), false);
    }
    let mut prefix = String::new();
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some(escaped) if escaped.is_ascii_punctuation() => prefix.push(escaped),
                // A class such as \d.
                _ => return (prefix, false),
            },
            '.' | '^' | '$' | '?' | '*' | '+' | '|' | '[' | '(' | '{' => {
                // These quantifiers make the character before them optional.
                if matches!(c, '?' | '*' | '{') {
                    prefix.pop();
                }
                return (prefix, false);
            }
            c => prefix.push(c),
        }
    }
    (prefix, true)
}

/// Whether `pattern` has a `|` outside every group.
fn top_level_alternation(pattern: &str) -> bool {
    let mut depth = 0_usize;
    let mut chars = pattern.chars();
    let mut class = false;
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                chars.next();
            }
            '[' if !class => class = true,
            ']' if class => class = false,
            '(' if !class => depth += 1,
            ')' if !class => depth = depth.saturating_sub(1),
            '|' if !class && depth == 0 => return true,
            _ => {}
        }
    }
    false
}

fn parse_subs(text: &str) -> Result<Vec<(String, String)>> {
    let mut subs = Vec::new();
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((from, to)) = line.split_once(char::is_whitespace) else {
            bail!("expected SOURCE DESTINATION in {line:?}");
        };
        let (from, to) = (from.trim_end_matches('/'), to.trim().trim_end_matches('/'));
        ensure!(
            from.starts_with('/') && to.starts_with('/'),
            "substitutions need absolute paths: {line:?}"
        );
        subs.push((from.to_owned(), to.to_owned()));
    }
    Ok(subs)
}

fn read_optional(root: &Root, path: &str) -> Result<Option<String>> {
    if root.regular_entry(path)?.is_none() {
        return Ok(None);
    }
    let mut text = String::new();
    let file = root.file(path).with_context(|| format!("opening {path}"))?;
    file.take(FILE_LIMIT + 1)
        .read_to_string(&mut text)
        .with_context(|| format!("reading {path}"))?;
    ensure!(text.len() as u64 <= FILE_LIMIT, "{path} is too large");
    Ok(Some(text))
}

/// Write `context` as the label of the entry `name` in `directory`, unless
/// it already has it. The entry may be a symlink, which keeps its own label.
pub(crate) fn set(directory: &std::fs::File, name: &str, context: &str) -> Result<()> {
    let path = format!("{}/{name}", Root::fd_path(directory).display());
    // libselinux stores the context with its terminating NUL.
    let value = format!("{context}\0");
    let mut current = [0_u8; 256];
    match rustix::fs::lgetxattr(&path, ATTRIBUTE, &mut current[..]) {
        Ok(len) if current[..len] == *value.as_bytes() => return Ok(()),
        Ok(_) | Err(Errno::NODATA | Errno::RANGE | Errno::NOTSUP) => {}
        Err(error) => return Err(error).with_context(|| format!("reading the label of {name}")),
    }
    rustix::fs::lsetxattr(
        &path,
        ATTRIBUTE,
        value.as_bytes(),
        rustix::fs::XattrFlags::empty(),
    )
    .with_context(|| format!("labeling {name} {context}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const POLICY: &str = r"
# Comments and blank lines are skipped.

/.*                     system_u:object_r:default_t:s0
/usr(/.*)?              system_u:object_r:usr_t:s0
/usr/bin(/.*)?          system_u:object_r:bin_t:s0
/usr/bin/sudo   --      system_u:object_r:sudo_exec_t:s0
/usr/lib/modules(/.*)?  system_u:object_r:modules_object_t:s0
/usr/lib/modules/[^/]+/vmlinuz  --  system_u:object_r:boot_t:s0
/etc(/.*)?              system_u:object_r:etc_t:s0
/etc/ssh        -d      system_u:object_r:sshd_config_dir_t:s0
/etc/mtab       -l      system_u:object_r:etc_runtime_t:s0
/proc(/.*)?             <<none>>
";

    fn labels(local: &str) -> Labels {
        Labels::parse([("file_contexts", POLICY), ("file_contexts.local", local)]).unwrap()
    }

    #[test]
    fn the_last_match_wins_after_exact_paths() {
        let labels = labels("");
        let label = |path, kind| labels.lookup(path, kind);
        assert_eq!(
            label("usr/share/doc", Kind::Dir),
            Some("system_u:object_r:usr_t:s0")
        );
        assert_eq!(
            label("usr/bin/ls", Kind::File),
            Some("system_u:object_r:bin_t:s0")
        );
        assert_eq!(
            label("usr/bin", Kind::Dir),
            Some("system_u:object_r:bin_t:s0")
        );
        assert_eq!(
            label("usr/bin/sudo", Kind::File),
            Some("system_u:object_r:sudo_exec_t:s0")
        );
        // A type restricts the specification to that kind of object.
        assert_eq!(
            label("usr/bin/sudo", Kind::Symlink),
            Some("system_u:object_r:bin_t:s0")
        );
        assert_eq!(
            label("etc/ssh", Kind::Dir),
            Some("system_u:object_r:sshd_config_dir_t:s0")
        );
        assert_eq!(
            label("etc/ssh", Kind::File),
            Some("system_u:object_r:etc_t:s0")
        );
        assert_eq!(
            label("etc/mtab", Kind::Symlink),
            Some("system_u:object_r:etc_runtime_t:s0")
        );
        assert_eq!(
            label("usr/lib/modules/7.0.0/vmlinuz", Kind::File),
            Some("system_u:object_r:boot_t:s0")
        );
        assert_eq!(
            label("usr/lib/modules/7.0.0/kernel/x.ko", Kind::File),
            Some("system_u:object_r:modules_object_t:s0")
        );
        assert_eq!(
            label("srv", Kind::Dir),
            Some("system_u:object_r:default_t:s0")
        );
        assert_eq!(label("proc/self", Kind::Dir), None);
        // Anchoring: a prefix of a longer name does not match.
        assert_eq!(
            label("usr/binary", Kind::Dir),
            Some("system_u:object_r:usr_t:s0")
        );
    }

    #[test]
    fn local_specifications_override_the_policy() {
        let labels = labels(
            "/usr/bin/tool  --  system_u:object_r:tool_exec_t:s0\n/srv/www(/.*)?  system_u:object_r:httpd_sys_content_t:s0\n",
        );
        assert_eq!(
            labels.lookup("usr/bin/tool", Kind::File),
            Some("system_u:object_r:tool_exec_t:s0")
        );
        assert_eq!(
            labels.lookup("srv/www/index.html", Kind::File),
            Some("system_u:object_r:httpd_sys_content_t:s0")
        );
    }

    #[test]
    fn substitutions_label_a_path_as_its_equivalent() {
        let mut labels = labels("");
        labels.subs = [
            parse_subs("/opt/bin /usr/bin\n").unwrap(),
            parse_subs("# dist\n/var/home /home\n/opt /usr\n").unwrap(),
        ];
        // Local substitutions apply first, then the distribution's.
        assert_eq!(
            labels.lookup("opt/bin/ls", Kind::File),
            Some("system_u:object_r:bin_t:s0")
        );
        assert_eq!(
            labels.lookup("opt/share", Kind::Dir),
            Some("system_u:object_r:usr_t:s0")
        );
        assert_eq!(
            labels.lookup("optional", Kind::Dir),
            Some("system_u:object_r:default_t:s0")
        );
    }

    #[test]
    fn literal_prefixes_never_exclude_a_match() {
        for (pattern, prefix, literal) in [
            ("/usr/bin/sudo", "/usr/bin/sudo", true),
            ("/usr/bin(/.*)?", "/usr/bin", false),
            ("/usr/lib/modules/[^/]+/vmlinuz", "/usr/lib/modules/", false),
            ("/usr/s?bin/x", "/usr/", false),
            ("/usr/lib/libc\\.so.*", "/usr/lib/libc.so", false),
            ("/a|/b", "", false),
            ("/(a|b)/c", "/", false),
        ] {
            assert_eq!(
                literal_prefix(pattern),
                (prefix.into(), literal),
                "{pattern}"
            );
        }
    }

    #[test]
    fn malformed_specifications_are_refused() {
        for line in [
            "/usr",
            "/usr -x system_u:object_r:usr_t:s0",
            "/usr( system_u:object_r:usr_t:s0",
            "/usr usr_t",
            "/usr -- a b c",
        ] {
            assert!(parse_spec(line).is_err(), "{line}");
        }
    }
}
