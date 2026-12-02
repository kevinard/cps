//! Build-time path patterns for `collect` and `discard` rules.
//!
//! A pattern is a root-relative path. A `**` component matches zero or more
//! whole components, or one or more at the end of the pattern. Inside a component, `*` matches any run of characters and
//! `?` matches one character. Every other character is literal.

use anyhow::{Result, ensure};

/// Check that a pattern is a well-formed root-relative path pattern.
pub(crate) fn validate(pattern: &str) -> Result<()> {
    ensure!(
        !pattern.is_empty()
            && !pattern.contains('\0')
            && pattern.split('/').all(|part| {
                !matches!(part, "" | "." | "..") && (part == "**" || !part.contains("**"))
            }),
        "invalid path pattern {pattern:?}; use root-relative components, with ** only as a whole component"
    );
    Ok(())
}

/// Match a validated pattern against a root-relative path.
pub(crate) fn matches(pattern: &str, path: &str) -> bool {
    let mut parts: Vec<_> = pattern.split('/').collect();
    // A trailing `**` names what is inside a directory, not the directory
    // itself: it is one component followed by any number more.
    if parts.last() == Some(&"**") {
        parts.insert(parts.len() - 1, "*");
    }
    let path: Vec<_> = path.split('/').collect();
    wildcard(
        &parts,
        &path,
        |part| *part == "**",
        |part, name| {
            let part: Vec<_> = part.chars().collect();
            let name: Vec<_> = name.chars().collect();
            wildcard(&part, &name, |&ch| ch == '*', |&p, &n| p == '?' || p == n)
        },
    )
}

/// Match `pattern` against `text`, where `is_star` items match any run of
/// items and `matches` compares the rest one to one. Backtracking only to
/// the last star keeps this linear in practice, whatever the stars.
pub(crate) fn wildcard<P, T>(
    pattern: &[P],
    text: &[T],
    is_star: impl Fn(&P) -> bool,
    matches: impl Fn(&P, &T) -> bool,
) -> bool {
    let (mut p, mut t) = (0, 0);
    let mut star = None;
    while t < text.len() {
        match pattern.get(p) {
            Some(item) if is_star(item) => {
                star = Some((p, t));
                p += 1;
            }
            Some(item) if matches(item, &text[t]) => {
                p += 1;
                t += 1;
            }
            _ => match star {
                Some((star_p, star_t)) => {
                    p = star_p + 1;
                    t = star_t + 1;
                    star = Some((star_p, star_t + 1));
                }
                None => return false,
            },
        }
    }
    pattern[p..].iter().all(is_star)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_recursive_wildcards_stay_fast() {
        let pattern = "**/".repeat(40) + "z";
        let path = "a/".repeat(60) + "b";
        assert!(!matches(&pattern, &path));
    }

    #[test]
    fn patterns_match_components_and_recursive_trees() {
        for (pattern, path) in [
            ("usr/bin/*", "usr/bin/ls"),
            ("usr/bin/*", "usr/bin/["),
            ("usr/lib/lib*.so.*", "usr/lib/libz.so.1.3"),
            ("usr/include/**", "usr/include/zlib.h"),
            ("usr/include/**", "usr/include/sys/a/b.h"),
            (
                "usr/share/locale/*/**",
                "usr/share/locale/fr/LC_MESSAGES/x.mo",
            ),
            ("**/*.la", "usr/lib/libz.la"),
            ("**", "a"),
            ("usr/**/man?", "usr/share/man1"),
            ("usr/bin/a*b*c", "usr/bin/axxbyyc"),
            ("usr/share/?", "usr/share/é"),
            ("**/a/**/b/**", "x/a/y/b/z"),
        ] {
            validate(pattern).unwrap();
            assert!(matches(pattern, path), "{pattern} should match {path}");
        }
        for (pattern, path) in [
            ("usr/bin/*", "usr/bin/sub/ls"),
            ("usr/bin/*", "usr/bin"),
            ("usr/include/**", "usr/include"),
            ("usr/lib/lib*.so", "usr/lib/libz.so.1"),
            ("usr/share/locale/*/**", "usr/share/locale/locale.alias"),
            ("usr/bin/a*b*c", "usr/bin/axxbyyca"),
            ("?", "ab"),
            ("usr/share/??", "usr/share/é"),
            ("**/a/**/b/**", "x/a/y/b"),
        ] {
            assert!(!matches(pattern, path), "{pattern} should not match {path}");
        }
        for invalid in [
            "",
            "/usr",
            "usr//bin",
            "usr/../etc",
            "usr/**a",
            "usr/a**",
            "./x",
        ] {
            assert!(validate(invalid).is_err(), "accepted {invalid:?}");
        }
    }
}
