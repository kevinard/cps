//! The canonical KDL text CPS writes for documents whose bytes are signed or
//! digested, such as package manifests.
//!
//! The `kdl` crate's formatter is not a specified format: a release may change
//! quoting, spacing, or number spelling. This writer is the specification of
//! the canonical form, so the same document produces the same bytes with any
//! CPS build:
//!
//! - Nodes are written one per line, indented four spaces per level, and every
//!   line ends with `\n`, including the last.
//! - A node is its name, then its arguments, then its properties, each
//!   preceded by one space and in document order. A node with children ends
//!   its line with ` {`, and a line with the parent's indentation and `}`
//!   closes the block. A node without children has no block.
//! - Node names and property keys are written bare when they are an ASCII
//!   letter followed by ASCII letters, digits, `-`, `_`, or `.`; otherwise
//!   they are quoted strings.
//! - String values are always quoted. `\` and `"` are escaped, as are
//!   newline, carriage return, tab, backspace, and form feed (`\n`, `\r`,
//!   `\t`, `\b`, `\f`). Every other code point that KDL 2.0 does not allow
//!   literally, or that is a control or bidirectional formatting character, is
//!   written as `\u{X}` with lowercase hexadecimal digits. Everything else is
//!   written as itself.
//! - Integers are decimal, with a leading `-` when negative. Booleans are
//!   `#true` and `#false`, and null is `#null`.
//! - Type annotations and comments are never written.

use std::collections::BTreeMap;
use std::fmt::Write as _;

#[cfg(test)]
use anyhow::{Result, bail, ensure};
use kdl::{KdlDocument, KdlEntry, KdlNode, KdlValue};

use crate::{
    boot::kernel::Kernel,
    file_caps::FileCapabilities,
    image::accounts,
    model::{
        Action, Dependency, DependencyTarget, MANIFEST_FORMAT, Manifest, MediatedLink,
        OptionalDependency,
    },
    systemd::Action as SystemdAction,
    triggers::Trigger,
};

/// Write `doc` in canonical form.
#[cfg(test)]
pub(crate) fn write(doc: &KdlDocument) -> Result<String> {
    let mut out = String::new();
    nodes(&mut out, doc, 0)?;
    Ok(out)
}

#[cfg(test)]
fn nodes(out: &mut String, doc: &KdlDocument, depth: usize) -> Result<()> {
    for node in doc.nodes() {
        self::node(out, node, depth)?;
    }
    Ok(())
}

#[cfg(test)]
fn node(out: &mut String, node: &KdlNode, depth: usize) -> Result<()> {
    ensure!(node.ty().is_none(), "canonical KDL has no type annotations");
    indent(out, depth);
    identifier(out, node.name().value());
    let (arguments, properties): (Vec<_>, Vec<_>) = node
        .entries()
        .iter()
        .partition(|entry| entry.name().is_none());
    for entry in arguments.into_iter().chain(properties) {
        ensure!(
            entry.ty().is_none(),
            "canonical KDL has no type annotations"
        );
        out.push(' ');
        if let Some(name) = entry.name() {
            identifier(out, name.value());
            out.push('=');
        }
        value(out, entry.value())?;
    }
    match node
        .children()
        .filter(|children| !children.nodes().is_empty())
    {
        Some(children) => {
            out.push_str(" {\n");
            nodes(out, children, depth + 1)?;
            indent(out, depth);
            out.push_str("}\n");
        }
        None => out.push('\n'),
    }
    Ok(())
}

#[cfg(test)]
fn indent(out: &mut String, depth: usize) {
    for _ in 0..depth {
        out.push_str("    ");
    }
}

/// Whether a node name or property key is written without quotes.
fn bare(name: &str) -> bool {
    let mut chars = name.chars();
    // KDL 2.0 reserves these words, so they cannot be bare identifiers.
    !matches!(name, "true" | "false" | "null" | "inf" | "nan")
        && chars
            .next()
            .is_some_and(|first| first.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

#[cfg(test)]
fn identifier(out: &mut String, name: &str) {
    if bare(name) {
        out.push_str(name);
    } else {
        string(out, name);
    }
}

#[cfg(test)]
fn value(out: &mut String, value: &KdlValue) -> Result<()> {
    match value {
        KdlValue::String(text) => string(out, text),
        KdlValue::Integer(number) => out.push_str(&number.to_string()),
        KdlValue::Bool(true) => out.push_str("#true"),
        KdlValue::Bool(false) => out.push_str("#false"),
        KdlValue::Null => out.push_str("#null"),
        KdlValue::Float(_) => bail!("canonical KDL has no floating-point values"),
    }
    Ok(())
}

fn string(out: &mut String, text: &str) {
    out.push('"');
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if escaped(c) => out.push_str(&format!("\\u{{{:x}}}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Code points written as `\u{X}`: controls, the KDL 2.0 newline and
/// disallowed code points, and bidirectional formatting characters.
fn escaped(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{200e}'
                | '\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2066}'..='\u{2069}'
                | '\u{feff}'
        )
}

/// Blocks nested deeper than this are left to the `kdl` crate.
const MAX_DEPTH: usize = 16;

/// Read `text` if it is exactly what [`write`] produces, and return `None`
/// for any other text, valid KDL or not.
///
/// The `kdl` crate parses about 1 MB/s, which made package manifests the
/// largest CPU cost of most commands. CPS writes manifests in canonical form,
/// so this reads them in one pass without backtracking.
///
/// The result does not keep the text's formatting. Parse a document that will
/// be edited and written back with [`document`](super::document).
pub(crate) fn read(text: &str) -> Option<KdlDocument> {
    let mut reader = Reader { rest: text };
    let doc = reader.nodes(0)?;
    reader.rest.is_empty().then_some(doc)
}

struct Reader<'a> {
    rest: &'a str,
}

impl<'a> Reader<'a> {
    fn take(&mut self, token: &str) -> bool {
        self.rest
            .strip_prefix(token)
            .map(|rest| self.rest = rest)
            .is_some()
    }

    /// Split off the longest prefix whose bytes all satisfy `accept`, which
    /// must hold only for ASCII.
    fn span(&mut self, accept: impl Fn(u8) -> bool) -> &'a str {
        let end = self
            .rest
            .bytes()
            .position(|byte| !accept(byte))
            .unwrap_or(self.rest.len());
        let (span, rest) = self.rest.split_at(end);
        self.rest = rest;
        span
    }

    fn indent(&mut self, depth: usize) -> bool {
        (0..depth).all(|_| self.take("    "))
    }

    /// Every node up to the end of the text or of the enclosing block.
    fn nodes(&mut self, depth: usize) -> Option<KdlDocument> {
        let mut doc = KdlDocument::new();
        loop {
            let start = self.rest;
            if start.is_empty() || !self.indent(depth) {
                self.rest = start;
                return Some(doc);
            }
            doc.nodes_mut().push(self.node(depth)?);
        }
    }

    fn node(&mut self, depth: usize) -> Option<KdlNode> {
        let mut node = KdlNode::new(self.identifier()?);
        let mut properties = false;
        loop {
            if self.take("\n") {
                return Some(node);
            }
            if self.take(" {\n") {
                if depth == MAX_DEPTH {
                    return None;
                }
                let children = self.nodes(depth + 1)?;
                if children.nodes().is_empty() || !self.indent(depth) || !self.take("}\n") {
                    return None;
                }
                node.set_children(children);
                return Some(node);
            }
            if !self.take(" ") {
                return None;
            }
            let entry = self.entry()?;
            // Arguments come before properties.
            if properties && entry.name().is_none() {
                return None;
            }
            properties = entry.name().is_some();
            node.push(entry);
        }
    }

    fn entry(&mut self) -> Option<KdlEntry> {
        if !self.rest.starts_with(|c: char| c.is_ascii_alphabetic()) {
            let start = self.rest;
            let value = self.value()?;
            if !self.rest.starts_with('=') {
                return Some(KdlEntry::new(value));
            }
            self.rest = start;
        }
        let name = self.identifier()?;
        self.take("=").then_some(())?;
        Some(KdlEntry::new_prop(name, self.value()?))
    }

    fn identifier(&mut self) -> Option<String> {
        if self.rest.starts_with('"') {
            // A name that needs no quotes is written bare.
            return self.string().filter(|name| !bare(name));
        }
        let name = self.span(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte));
        bare(name).then(|| name.to_owned())
    }

    fn value(&mut self) -> Option<KdlValue> {
        match self.rest.as_bytes().first()? {
            b'"' => self.string().map(KdlValue::String),
            b'#' => {
                self.take("#");
                match self.span(|byte| byte.is_ascii_alphabetic()) {
                    "true" => Some(KdlValue::Bool(true)),
                    "false" => Some(KdlValue::Bool(false)),
                    "null" => Some(KdlValue::Null),
                    _ => None,
                }
            }
            _ => {
                let digits = self.span(|byte| byte.is_ascii_digit() || byte == b'-');
                let number = digits.parse::<i128>().ok()?;
                // `parse` also accepts leading zeros and `-0`.
                (number.to_string() == digits).then_some(KdlValue::Integer(number))
            }
        }
    }

    fn string(&mut self) -> Option<String> {
        self.take("\"").then_some(())?;
        let mut value = String::new();
        loop {
            let end = self
                .rest
                .find(|c: char| matches!(c, '"' | '\\') || escaped(c))?;
            let (plain, rest) = self.rest.split_at(end);
            value.push_str(plain);
            self.rest = rest;
            if self.take("\"") {
                return Some(value);
            }
            // Anything but a backslash here must be written as an escape.
            self.take("\\").then_some(())?;
            let escape = self.rest.chars().next()?;
            self.rest = &self.rest[escape.len_utf8()..];
            value.push(match escape {
                '\\' | '"' => escape,
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                'b' => '\u{8}',
                'f' => '\u{c}',
                'u' => {
                    self.take("{").then_some(())?;
                    let digits = self.span(|byte| byte.is_ascii_hexdigit());
                    self.take("}").then_some(())?;
                    let c = char::from_u32(u32::from_str_radix(digits, 16).ok()?)?;
                    let short = matches!(c, '\n' | '\r' | '\t' | '\u{8}' | '\u{c}');
                    if short || !escaped(c) || format!("{:x}", u32::from(c)) != digits {
                        return None;
                    }
                    c
                }
                _ => return None,
            });
        }
    }

    /// Read a quoted string without allocating when it has no escapes.
    fn string_cow(&mut self) -> Option<std::borrow::Cow<'a, str>> {
        self.take("\"").then_some(())?;
        // Fast path: scan bytes for plain ASCII strings without escapes.
        let bytes = self.rest.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            if b == b'"' {
                let plain = &self.rest[..i];
                self.rest = &self.rest[i + 1..];
                return Some(std::borrow::Cow::Borrowed(plain));
            }
            if b == b'\\' || !(0x20..0x7f).contains(&b) {
                break;
            }
            i += 1;
        }
        // Fallback to general string parser from before the opening quote.
        let mut value = String::from(&self.rest[..i]);
        self.rest = &self.rest[i..];
        loop {
            let end = self
                .rest
                .find(|c: char| matches!(c, '"' | '\\') || escaped(c))?;
            let (plain, rest) = self.rest.split_at(end);
            value.push_str(plain);
            self.rest = rest;
            if self.take("\"") {
                return Some(std::borrow::Cow::Owned(value));
            }
            self.take("\\").then_some(())?;
            let escape = self.rest.chars().next()?;
            self.rest = &self.rest[escape.len_utf8()..];
            value.push(match escape {
                '\\' | '"' => escape,
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                'b' => '\u{8}',
                'f' => '\u{c}',
                'u' => {
                    self.take("{").then_some(())?;
                    let digits = self.span(|byte| byte.is_ascii_hexdigit());
                    self.take("}").then_some(())?;
                    let c = char::from_u32(u32::from_str_radix(digits, 16).ok()?)?;
                    let short = matches!(c, '\n' | '\r' | '\t' | '\u{8}' | '\u{c}');
                    if short || !escaped(c) || format!("{:x}", u32::from(c)) != digits {
                        return None;
                    }
                    c
                }
                _ => return None,
            });
        }
    }

    fn u64_val(&mut self) -> Option<u64> {
        let digits = self.span(|byte| byte.is_ascii_digit());
        if digits.is_empty() || (digits.len() > 1 && digits.starts_with('0')) {
            return None;
        }
        digits.parse::<u64>().ok()
    }

    fn i32_val(&mut self) -> Option<i32> {
        let digits = self.span(|byte| byte.is_ascii_digit() || byte == b'-');
        let number = digits.parse::<i32>().ok()?;
        let mut check = String::new();
        let _ = write!(check, "{number}");
        (check == digits).then_some(number)
    }

    fn bool_val(&mut self) -> Option<bool> {
        if self.take("#true") {
            Some(true)
        } else if self.take("#false") {
            Some(false)
        } else {
            None
        }
    }

    fn prop_key(&mut self) -> Option<&'a str> {
        let key = self.span(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte));
        if bare(key) && self.take("=") {
            Some(key)
        } else {
            None
        }
    }
}

/// Parse a canonical package manifest directly into `Manifest` without building
/// an intermediate `KdlDocument` DOM. Returns `None` for any non-canonical or
/// invalid text so the caller falls back to the full KDL parser for exact
/// error reporting and non-canonical documents.
pub(crate) fn parse_manifest_direct(text: &str) -> Option<Manifest> {
    let mut r = Reader { rest: text };
    if !r.take("schema-version 1 kind=\"package-manifest\"\npackage ") {
        return None;
    }
    let name = r.string_cow()?.into_owned();
    let mut publisher = None;
    let mut version = None;
    let mut upstream_version = None;
    let mut architecture = None;
    let mut requires_reboot = false;
    let mut summary = None;
    let mut license = None;
    let mut homepage = None;
    let mut source_url = None;
    let mut source_repo = None;
    let mut seen_reboot = false;

    let has_children = loop {
        if r.take("\n") {
            break false;
        }
        if r.take(" {\n") {
            break true;
        }
        if !r.take(" ") {
            return None;
        }
        match r.prop_key()? {
            "publisher" if publisher.is_none() => publisher = Some(r.string_cow()?.into_owned()),
            "version" if version.is_none() => {
                version = Some(r.string_cow()?.parse().ok()?);
            }
            "upstream-version" if upstream_version.is_none() => {
                upstream_version = Some(r.string_cow()?.into_owned());
            }
            "architecture" if architecture.is_none() => {
                architecture = Some(r.string_cow()?.into_owned());
            }
            "requires-reboot" if !seen_reboot => {
                requires_reboot = r.bool_val()?;
                seen_reboot = true;
            }
            "summary" if summary.is_none() => summary = Some(r.string_cow()?.into_owned()),
            "license" if license.is_none() => license = Some(r.string_cow()?.into_owned()),
            "homepage" if homepage.is_none() => homepage = Some(r.string_cow()?.into_owned()),
            "source-url" if source_url.is_none() => source_url = Some(r.string_cow()?.into_owned()),
            "source-repo" if source_repo.is_none() => {
                source_repo = Some(r.string_cow()?.into_owned());
            }
            _ => return None,
        }
    };

    let mut manifest = Manifest {
        format: MANIFEST_FORMAT,
        name,
        publisher: publisher?,
        version: version?,
        upstream_version,
        architecture,
        summary,
        license,
        homepage,
        source_url,
        source_repo,
        dependency: Vec::new(),
        provides: BTreeMap::new(),
        optional_dependencies: Vec::new(),
        action: Vec::new(),
        mediated_links: BTreeMap::new(),
        systemd: Vec::new(),
        triggers: Vec::new(),
        kernel: None,
        requires_reboot,
    };

    if has_children {
        // Estimate action count from line count to avoid repeated Vec reallocations.
        let est_actions = r.rest.len() / 160;
        if est_actions > 8 {
            manifest.action.reserve(est_actions);
        }
        let mut child_count = 0usize;
        while r.take("    ") {
            child_count += 1;
            let node_name = r.span(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte));
            match node_name {
                "file" => {
                    if !r.take(" ") {
                        return None;
                    }
                    let path = r.string_cow()?.into_owned();
                    let mut mode = None;
                    let mut owner = None;
                    let mut group = None;
                    let mut architecture = None;
                    let mut facet = None;
                    let mut preserve = false;
                    let mut seen_preserve = false;
                    let mut original_name = None;
                    let mut sha256 = None;
                    let mut size = None;
                    let mut capabilities = None;
                    loop {
                        if r.take("\n") {
                            break;
                        }
                        if !r.take(" ") {
                            return None;
                        }
                        match r.prop_key()? {
                            "mode" if mode.is_none() => mode = Some(r.string_cow()?.into_owned()),
                            "preserve" if !seen_preserve => {
                                preserve = r.bool_val()?;
                                seen_preserve = true;
                            }
                            "original-name" if original_name.is_none() => {
                                original_name = Some(r.string_cow()?.into_owned());
                            }
                            "sha256" if sha256.is_none() => {
                                sha256 = Some(r.string_cow()?.into_owned());
                            }
                            "size" if size.is_none() => size = Some(r.u64_val()?),
                            "capabilities" if capabilities.is_none() => {
                                let caps = r.string_cow()?;
                                capabilities = Some(FileCapabilities::parse(&caps).ok()?);
                            }
                            "owner" if owner.is_none() => {
                                owner = Some(r.string_cow()?.into_owned());
                            }
                            "group" if group.is_none() => {
                                group = Some(r.string_cow()?.into_owned());
                            }
                            "facet" if facet.is_none() => {
                                facet = Some(r.string_cow()?.into_owned());
                            }
                            "architecture" if architecture.is_none() => {
                                architecture = Some(r.string_cow()?.into_owned());
                            }
                            _ => return None,
                        }
                    }
                    manifest.action.push(Action::File {
                        path,
                        mode: mode?,
                        owner: owner.unwrap_or_else(|| accounts::ROOT.to_owned()),
                        group: group.unwrap_or_else(|| accounts::ROOT.to_owned()),
                        preserve,
                        facet,
                        architecture,
                        sha256,
                        size,
                        capabilities,
                        original_name,
                    });
                }
                "dir" => {
                    if !r.take(" ") {
                        return None;
                    }
                    let path = r.string_cow()?.into_owned();
                    let mut mode = None;
                    let mut owner = None;
                    let mut group = None;
                    let mut facet = None;
                    let mut architecture = None;
                    loop {
                        if r.take("\n") {
                            break;
                        }
                        if !r.take(" ") {
                            return None;
                        }
                        match r.prop_key()? {
                            "mode" if mode.is_none() => mode = Some(r.string_cow()?.into_owned()),
                            "owner" if owner.is_none() => {
                                owner = Some(r.string_cow()?.into_owned());
                            }
                            "group" if group.is_none() => {
                                group = Some(r.string_cow()?.into_owned());
                            }
                            "facet" if facet.is_none() => {
                                facet = Some(r.string_cow()?.into_owned());
                            }
                            "architecture" if architecture.is_none() => {
                                architecture = Some(r.string_cow()?.into_owned());
                            }
                            _ => return None,
                        }
                    }
                    manifest.action.push(Action::Dir {
                        path,
                        mode: mode?,
                        owner: owner.unwrap_or_else(|| accounts::ROOT.to_owned()),
                        group: group.unwrap_or_else(|| accounts::ROOT.to_owned()),
                        facet,
                        architecture,
                    });
                }
                "symlink" => {
                    if !r.take(" ") {
                        return None;
                    }
                    let path = r.string_cow()?.into_owned();
                    let mut target = None;
                    let mut owner = None;
                    let mut group = None;
                    let mut facet = None;
                    let mut architecture = None;
                    loop {
                        if r.take("\n") {
                            break;
                        }
                        if !r.take(" ") {
                            return None;
                        }
                        match r.prop_key()? {
                            "target" if target.is_none() => {
                                target = Some(r.string_cow()?.into_owned());
                            }
                            "owner" if owner.is_none() => {
                                owner = Some(r.string_cow()?.into_owned());
                            }
                            "group" if group.is_none() => {
                                group = Some(r.string_cow()?.into_owned());
                            }
                            "facet" if facet.is_none() => {
                                facet = Some(r.string_cow()?.into_owned());
                            }
                            "architecture" if architecture.is_none() => {
                                architecture = Some(r.string_cow()?.into_owned());
                            }
                            _ => return None,
                        }
                    }
                    manifest.action.push(Action::Symlink {
                        path,
                        target: target?,
                        owner: owner.unwrap_or_else(|| accounts::ROOT.to_owned()),
                        group: group.unwrap_or_else(|| accounts::ROOT.to_owned()),
                        facet,
                        architecture,
                    });
                }
                "hardlink" => {
                    if !r.take(" ") {
                        return None;
                    }
                    let path = r.string_cow()?.into_owned();
                    let mut target = None;
                    let mut facet = None;
                    let mut architecture = None;
                    loop {
                        if r.take("\n") {
                            break;
                        }
                        if !r.take(" ") {
                            return None;
                        }
                        match r.prop_key()? {
                            "target" if target.is_none() => {
                                target = Some(r.string_cow()?.into_owned());
                            }
                            "facet" if facet.is_none() => {
                                facet = Some(r.string_cow()?.into_owned());
                            }
                            "architecture" if architecture.is_none() => {
                                architecture = Some(r.string_cow()?.into_owned());
                            }
                            _ => return None,
                        }
                    }
                    manifest.action.push(Action::Hardlink {
                        path,
                        target: target?,
                        facet,
                        architecture,
                    });
                }
                "require" | "require-capability" | "recommends" | "incorporate" | "exclude" => {
                    if !r.take(" ") {
                        return None;
                    }
                    let target = parse_target_direct(&mut r)?;
                    manifest.dependency.push(match node_name {
                        "require" => Dependency::Require(target),
                        "require-capability" => Dependency::RequireCapability(target),
                        "recommends" => Dependency::Recommend(target),
                        "incorporate" => Dependency::Incorporate(target),
                        "exclude" => Dependency::Exclude(target),
                        _ => unreachable!(),
                    });
                }
                "require-any" => {
                    if !r.take(" {\n") {
                        return None;
                    }
                    let mut alternatives = Vec::new();
                    while r.take("        package ") {
                        alternatives.push(parse_target_direct(&mut r)?);
                    }
                    if alternatives.is_empty() || !r.take("    }\n") {
                        return None;
                    }
                    manifest
                        .dependency
                        .push(Dependency::RequireAny { alternatives });
                }
                "conditional" => {
                    if !r.take(" ") {
                        return None;
                    }
                    let package = r.string_cow()?.into_owned();
                    let mut version = None;
                    let mut when = None;
                    let mut when_version = None;
                    loop {
                        if r.take("\n") {
                            break;
                        }
                        if !r.take(" ") {
                            return None;
                        }
                        match r.prop_key()? {
                            "version" if version.is_none() => {
                                version = Some(r.string_cow()?.into_owned());
                            }
                            "when" if when.is_none() => {
                                when = Some(r.string_cow()?.into_owned());
                            }
                            "when-version" if when_version.is_none() => {
                                when_version = Some(r.string_cow()?.into_owned());
                            }
                            _ => return None,
                        }
                    }
                    manifest.dependency.push(Dependency::Conditional {
                        target: DependencyTarget { package, version },
                        predicate: DependencyTarget {
                            package: when?,
                            version: when_version,
                        },
                    });
                }
                "provides" => {
                    if !r.take(" ") {
                        return None;
                    }
                    let cap = r.string_cow()?.into_owned();
                    let mut version = None;
                    loop {
                        if r.take("\n") {
                            break;
                        }
                        if !r.take(" ") {
                            return None;
                        }
                        match r.prop_key()? {
                            "version" if version.is_none() => {
                                version = Some(r.string_cow()?.parse().ok()?);
                            }
                            _ => return None,
                        }
                    }
                    if manifest.provides.insert(cap, version).is_some() {
                        return None;
                    }
                }
                "optional" => {
                    if !r.take(" ") {
                        return None;
                    }
                    let package = r.string_cow()?.into_owned();
                    let mut version = None;
                    let mut description = None;
                    loop {
                        if r.take("\n") {
                            break;
                        }
                        if !r.take(" ") {
                            return None;
                        }
                        match r.prop_key()? {
                            "version" if version.is_none() => {
                                version = Some(r.string_cow()?.into_owned());
                            }
                            "description" if description.is_none() => {
                                description = Some(r.string_cow()?.into_owned());
                            }
                            _ => return None,
                        }
                    }
                    manifest.optional_dependencies.push(OptionalDependency {
                        target: DependencyTarget { package, version },
                        description: description?,
                    });
                }
                "mediate" => {
                    if !r.take(" ") {
                        return None;
                    }
                    let path = r.string_cow()?.into_owned();
                    let mut group = None;
                    let mut priority = None;
                    loop {
                        if r.take("\n") {
                            break;
                        }
                        if !r.take(" ") {
                            return None;
                        }
                        match r.prop_key()? {
                            "group" if group.is_none() => {
                                group = Some(r.string_cow()?.into_owned());
                            }
                            "priority" if priority.is_none() => priority = Some(r.i32_val()?),
                            _ => return None,
                        }
                    }
                    if manifest
                        .mediated_links
                        .insert(
                            path,
                            MediatedLink {
                                group: group?,
                                priority: priority.unwrap_or(0),
                            },
                        )
                        .is_some()
                    {
                        return None;
                    }
                }
                "sysusers" | "tmpfiles" | "preset" => {
                    if !r.take(" ") {
                        return None;
                    }
                    let value = r.string_cow()?.into_owned();
                    if !r.take("\n") {
                        return None;
                    }
                    manifest.systemd.push(match node_name {
                        "sysusers" => SystemdAction::Sysusers(value),
                        "tmpfiles" => SystemdAction::Tmpfiles(value),
                        "preset" => SystemdAction::Preset(value),
                        _ => unreachable!(),
                    });
                }
                "trigger" => {
                    if !r.take(" ") {
                        return None;
                    }
                    let name = r.string_cow()?.into_owned();
                    let mut timeout = None;
                    let has_block = loop {
                        if r.take("\n") {
                            break false;
                        }
                        if r.take(" {\n") {
                            break true;
                        }
                        if !r.take(" ") {
                            return None;
                        }
                        match r.prop_key()? {
                            "timeout" if timeout.is_none() => {
                                timeout = Some(u32::try_from(r.u64_val()?).ok()?);
                            }
                            _ => return None,
                        }
                    };
                    let mut trigger = Trigger {
                        name,
                        handler: None,
                        args: Vec::new(),
                        watch: Vec::new(),
                        outputs: Vec::new(),
                        reload: Vec::new(),
                        restart: Vec::new(),
                        timeout,
                    };
                    if has_block {
                        let mut count = 0usize;
                        while r.take("        ") {
                            count += 1;
                            let kind = r.span(|byte| {
                                byte.is_ascii_alphanumeric() || b"-_.".contains(&byte)
                            });
                            if kind == "run" {
                                if trigger.handler.is_some() || !r.take(" ") {
                                    return None;
                                }
                                trigger.handler = Some(r.string_cow()?.into_owned());
                                loop {
                                    if r.take("\n") {
                                        break;
                                    }
                                    if !r.take(" ") {
                                        return None;
                                    }
                                    trigger.args.push(r.string_cow()?.into_owned());
                                }
                            } else {
                                if !r.take(" ") {
                                    return None;
                                }
                                let val = r.string_cow()?.into_owned();
                                if !r.take("\n") {
                                    return None;
                                }
                                match kind {
                                    "watch" => trigger.watch.push(val),
                                    "output" => trigger.outputs.push(val),
                                    "reload" => trigger.reload.push(val),
                                    "restart" => trigger.restart.push(val),
                                    _ => return None,
                                }
                            }
                        }
                        if count == 0 || !r.take("    }\n") {
                            return None;
                        }
                    }
                    manifest.triggers.push(trigger);
                }
                "kernel-install" => {
                    if manifest.kernel.is_some() || !r.take(" ") {
                        return None;
                    }
                    let release = r.string_cow()?.into_owned();
                    let mut initrd = false;
                    let mut seen_initrd = false;
                    loop {
                        if r.take("\n") {
                            break;
                        }
                        if !r.take(" ") {
                            return None;
                        }
                        match r.prop_key()? {
                            "initrd" if !seen_initrd => {
                                initrd = r.bool_val()?;
                                seen_initrd = true;
                            }
                            _ => return None,
                        }
                    }
                    manifest.kernel = Some(Kernel { release, initrd });
                }
                _ => return None,
            }
        }
        if child_count == 0 || !r.take("}\n") {
            return None;
        }
    }
    r.rest.is_empty().then_some(manifest)
}

fn parse_target_direct(r: &mut Reader<'_>) -> Option<DependencyTarget> {
    let package = r.string_cow()?.into_owned();
    let mut version = None;
    loop {
        if r.take("\n") {
            break;
        }
        if !r.take(" ") {
            return None;
        }
        match r.prop_key()? {
            "version" if version.is_none() => version = Some(r.string_cow()?.into_owned()),
            _ => return None,
        }
    }
    Some(DependencyTarget { package, version })
}

/// Write a manifest in canonical KDL form directly into a `String` without
/// constructing a `KdlDocument`. Produces byte-for-byte identical output to
/// building a `KdlDocument` and running [`write`].
pub(crate) fn write_manifest_direct(manifest: &Manifest) -> String {
    let capacity = 256
        + manifest.action.len() * 160
        + manifest.dependency.len() * 48
        + manifest.provides.len() * 48;
    let mut out = String::with_capacity(capacity);
    let _ = writeln!(
        out,
        "schema-version {} kind=\"package-manifest\"",
        manifest.format
    );
    out.push_str("package ");
    string(&mut out, &manifest.name);
    out.push_str(" publisher=");
    string(&mut out, &manifest.publisher);
    out.push_str(" version=");
    string(&mut out, &manifest.version.to_string());
    if let Some(version) = &manifest.upstream_version {
        out.push_str(" upstream-version=");
        string(&mut out, version);
    }
    if let Some(architecture) = &manifest.architecture {
        out.push_str(" architecture=");
        string(&mut out, architecture);
    }
    if manifest.requires_reboot {
        out.push_str(" requires-reboot=#true");
    }
    if let Some(summary) = &manifest.summary {
        out.push_str(" summary=");
        string(&mut out, summary);
    }
    for (key, value) in [
        ("license", &manifest.license),
        ("homepage", &manifest.homepage),
        ("source-url", &manifest.source_url),
        ("source-repo", &manifest.source_repo),
    ] {
        if let Some(value) = value {
            out.push(' ');
            out.push_str(key);
            out.push('=');
            string(&mut out, value);
        }
    }
    let has_children = !manifest.dependency.is_empty()
        || !manifest.provides.is_empty()
        || !manifest.optional_dependencies.is_empty()
        || !manifest.mediated_links.is_empty()
        || !manifest.action.is_empty()
        || !manifest.systemd.is_empty()
        || !manifest.triggers.is_empty()
        || manifest.kernel.is_some();
    if !has_children {
        out.push('\n');
        return out;
    }
    out.push_str(" {\n");
    let write_target = |out: &mut String, indent: &str, kind: &str, target: &DependencyTarget| {
        out.push_str(indent);
        out.push_str(kind);
        out.push(' ');
        string(out, &target.package);
        if let Some(version) = &target.version {
            out.push_str(" version=");
            string(out, version);
        }
        out.push('\n');
    };
    for dependency in &manifest.dependency {
        match dependency {
            Dependency::Require(target) => write_target(&mut out, "    ", "require", target),
            Dependency::RequireCapability(target) => {
                write_target(&mut out, "    ", "require-capability", target);
            }
            Dependency::Recommend(target) => write_target(&mut out, "    ", "recommends", target),
            Dependency::Incorporate(target) => {
                write_target(&mut out, "    ", "incorporate", target);
            }
            Dependency::Exclude(target) => write_target(&mut out, "    ", "exclude", target),
            Dependency::RequireAny { alternatives } => {
                if alternatives.is_empty() {
                    out.push_str("    require-any\n");
                } else {
                    out.push_str("    require-any {\n");
                    for target in alternatives {
                        write_target(&mut out, "        ", "package", target);
                    }
                    out.push_str("    }\n");
                }
            }
            Dependency::Conditional { target, predicate } => {
                out.push_str("    conditional ");
                string(&mut out, &target.package);
                if let Some(version) = &target.version {
                    out.push_str(" version=");
                    string(&mut out, version);
                }
                out.push_str(" when=");
                string(&mut out, &predicate.package);
                if let Some(version) = &predicate.version {
                    out.push_str(" when-version=");
                    string(&mut out, version);
                }
                out.push('\n');
            }
        }
    }
    for (name, version) in &manifest.provides {
        out.push_str("    provides ");
        string(&mut out, name);
        if let Some(version) = version {
            out.push_str(" version=");
            string(&mut out, &version.to_string());
        }
        out.push('\n');
    }
    for optional in &manifest.optional_dependencies {
        out.push_str("    optional ");
        string(&mut out, &optional.target.package);
        if let Some(version) = &optional.target.version {
            out.push_str(" version=");
            string(&mut out, version);
        }
        out.push_str(" description=");
        string(&mut out, &optional.description);
        out.push('\n');
    }
    for (path, link) in &manifest.mediated_links {
        out.push_str("    mediate ");
        string(&mut out, path);
        out.push_str(" group=");
        string(&mut out, &link.group);
        if link.priority != 0 {
            let _ = write!(out, " priority={}", link.priority);
        }
        out.push('\n');
    }
    for action in &manifest.action {
        out.push_str("    ");
        out.push_str(match action {
            Action::File { .. } => "file ",
            Action::Dir { .. } => "dir ",
            Action::Symlink { .. } => "symlink ",
            Action::Hardlink { .. } => "hardlink ",
        });
        string(&mut out, action.path());
        let owner = match action {
            Action::File {
                owner,
                group,
                mode,
                preserve,
                original_name,
                sha256,
                size,
                capabilities,
                ..
            } => {
                out.push_str(" mode=");
                string(&mut out, mode);
                if *preserve {
                    out.push_str(" preserve=#true");
                }
                if let Some(original_name) = original_name {
                    out.push_str(" original-name=");
                    string(&mut out, original_name);
                }
                if let Some(sha256) = sha256 {
                    out.push_str(" sha256=");
                    string(&mut out, sha256);
                }
                if let Some(size) = size {
                    let _ = write!(out, " size={size}");
                }
                if let Some(capabilities) = capabilities {
                    out.push_str(" capabilities=");
                    string(&mut out, &capabilities.to_string());
                }
                Some((owner, group))
            }
            Action::Dir {
                owner, group, mode, ..
            } => {
                out.push_str(" mode=");
                string(&mut out, mode);
                Some((owner, group))
            }
            Action::Symlink {
                owner,
                group,
                target,
                ..
            } => {
                out.push_str(" target=");
                string(&mut out, target);
                Some((owner, group))
            }
            Action::Hardlink { target, .. } => {
                out.push_str(" target=");
                string(&mut out, target);
                None
            }
        };
        if let Some((owner, group)) = owner {
            if owner != accounts::ROOT {
                out.push_str(" owner=");
                string(&mut out, owner);
            }
            if group != accounts::ROOT {
                out.push_str(" group=");
                string(&mut out, group);
            }
        }
        let selectors = action.selectors();
        if let Some(facet) = selectors.facet {
            out.push_str(" facet=");
            string(&mut out, facet);
        }
        if let Some(arch) = selectors.arch {
            out.push_str(" architecture=");
            string(&mut out, arch);
        }
        out.push('\n');
    }
    for effect in &manifest.systemd {
        out.push_str("    ");
        out.push_str(effect.kind());
        out.push(' ');
        string(&mut out, effect.name());
        out.push('\n');
    }
    for trigger in &manifest.triggers {
        out.push_str("    trigger ");
        string(&mut out, &trigger.name);
        if let Some(timeout) = trigger.timeout {
            let _ = write!(out, " timeout={timeout}");
        }
        let trigger_has_children = trigger.handler.is_some()
            || !trigger.watch.is_empty()
            || !trigger.outputs.is_empty()
            || !trigger.reload.is_empty()
            || !trigger.restart.is_empty();
        if trigger_has_children {
            out.push_str(" {\n");
            if let Some(handler) = &trigger.handler {
                out.push_str("        run ");
                string(&mut out, handler);
                for arg in &trigger.args {
                    out.push(' ');
                    string(&mut out, arg);
                }
                out.push('\n');
            }
            for (kind, values) in [
                ("watch", &trigger.watch),
                ("output", &trigger.outputs),
                ("reload", &trigger.reload),
                ("restart", &trigger.restart),
            ] {
                for value in values {
                    out.push_str("        ");
                    out.push_str(kind);
                    out.push(' ');
                    string(&mut out, value);
                    out.push('\n');
                }
            }
            out.push_str("    }\n");
        } else {
            out.push('\n');
        }
    }
    if let Some(kernel) = &manifest.kernel {
        out.push_str("    kernel-install ");
        string(&mut out, &kernel.release);
        if kernel.initrd {
            out.push_str(" initrd=#true");
        }
        out.push('\n');
    }
    out.push_str("}\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_the_specified_bytes() -> Result<()> {
        let doc = super::super::document(concat!(
            "// comments are dropped\n",
            "schema-version 1 kind=package-manifest\n",
            "package \"a/b\" publisher=canopa  version=\"1.0.0-0\" requires-reboot=#true {\n",
            "  file \"usr/bin/x\" mode=\"0755\" size=-1 \"preserve\"=#false\n",
            "  dir #\"with \"quote\" and \\ slash\"# mode=\"0755\" {}\n",
            "  trigger t { watch \"line\\nbreak\\ttab\\u{7f}\\u{202e}é\" }\n",
            "  \"odd name\" key=#null\n",
            "}",
        ))?;
        assert_eq!(
            write(&doc)?,
            concat!(
                "schema-version 1 kind=\"package-manifest\"\n",
                "package \"a/b\" publisher=\"canopa\" version=\"1.0.0-0\" requires-reboot=#true {\n",
                "    file \"usr/bin/x\" mode=\"0755\" size=-1 preserve=#false\n",
                "    dir \"with \\\"quote\\\" and \\\\ slash\" mode=\"0755\"\n",
                "    trigger \"t\" {\n",
                "        watch \"line\\nbreak\\ttab\\u{7f}\\u{202e}é\"\n",
                "    }\n",
                "    \"odd name\" key=#null\n",
                "}\n",
            )
        );
        Ok(())
    }

    #[test]
    fn canonical_text_parses_back_to_itself() -> Result<()> {
        let text = "a \"\\u{0}\\u{85}\\u{2028}\\u{feff}x\" \"\\\\\\\"\\b\\f\\r\"\n";
        let doc = super::super::document(text)?;
        assert_eq!(write(&doc)?, text);
        assert_eq!(write(&super::super::document(&write(&doc)?)?)?, text);
        Ok(())
    }

    #[test]
    fn quotes_names_that_kdl_reserves() -> Result<()> {
        let text = "\"null\" \"true\"=#false \"inf\"=1 \"nan\"=2 \"false\"=#null nul=3\n";
        let doc = super::super::document(text)?;
        assert_eq!(write(&doc)?, text);
        assert_eq!(write(&super::super::document(&write(&doc)?)?)?, text);
        Ok(())
    }

    #[test]
    fn refuses_what_it_cannot_write_canonically() {
        for text in ["a 1.5", "(t)a", "a (t)\"x\""] {
            let doc = super::super::document(text).expect(text);
            assert!(write(&doc).is_err(), "{text}");
        }
    }

    /// What the reader accepts, the `kdl` crate must read the same way.
    fn check_reader(text: &str) -> bool {
        let Some(doc) = read(text) else { return false };
        assert_eq!(write(&doc).unwrap(), text);
        let parsed = KdlDocument::parse_v2(text).expect(text);
        assert_eq!(write(&parsed).unwrap(), text);
        true
    }

    #[test]
    fn the_reader_accepts_exactly_the_canonical_form() {
        for text in [
            "",
            "a\n",
            "a \"\" -1 0 #null b=#true \"c d\"=\"\\\\\\\"\\n\\u{202e}é\"\n",
            "a {\n    b {\n        c \"x\"\n    }\n    d\n}\ne\n",
            "\"null\" \"true\"=1\n",
        ] {
            assert!(check_reader(text), "{text:?}");
        }
        for text in [
            "a",
            " a\n",
            "a \n",
            "a  1\n",
            "a b\n",
            "a 01\n",
            "a -0\n",
            "a +1\n",
            "a 1.5\n",
            "a b=1 2\n",
            "\"a\"\n",
            "a \"b\"=1\n",
            "a {\n}\n",
            "a {\n  b\n}\n",
            "a {\n    b\n",
            "a { b; }\n",
            "a \"\"\"\nx\n\"\"\"\n",
            "a \"\\u{61}\" \"\\u{A0}\"\n",
            "a \"\\u{a}\"\n",
            "a \"\\s\"\n",
            "a \"\t\"\n",
            "a \"\u{feff}\"\n",
            "a (t)1\n",
            "a #inf\n",
            "null\n",
            "a // b\n",
            "/-a\n",
        ] {
            assert!(read(text).is_none(), "{text:?}");
        }
    }

    #[test]
    fn the_reader_agrees_with_the_kdl_crate_on_mutated_text() {
        let seed = concat!(
            "schema-version 1 kind=\"package-manifest\"\n",
            "package \"a/b\" publisher=\"canopa\" requires-reboot=#true {\n",
            "    file \"usr/bin/x\" mode=\"0755\" size=-1 facet=#null\n",
            "    trigger \"t\" {\n",
            "        watch \"line\\nbreak\\t\\u{7f}é\"\n",
            "    }\n",
            "    \"odd name\" key=12\n",
            "}\n",
        );
        let mut mutator = crate::test_support::Mutator::new(7);
        let mut accepted = 0;
        for _ in 0..20_000 {
            let bytes = mutator.mutate(seed.as_bytes());
            if let Ok(text) = std::str::from_utf8(&bytes) {
                accepted += usize::from(check_reader(text));
            }
        }
        assert!(accepted > 100, "{accepted}");
    }

    #[test]
    fn direct_manifest_codec_matches_dom_parser_and_canonical_writer() {
        let rich = concat!(
            "schema-version 1 kind=\"package-manifest\"\n",
            "package \"demo/tool\" publisher=\"canopa\" version=\"1.2.3-4\" architecture=\"x86_64\" requires-reboot=#true summary=\"héllo\\nworld \\\"quoted\\\" \\u{202e}\" license=\"MIT\" {\n",
            "    require \"core/base\" version=\">=1.0.0\"\n",
            "    provides \"virtual/tool\" version=\"1.2\"\n",
            "    optional \"extra/plugin\" version=\">=1.0\" description=\"plugin support\"\n",
            "    mediate \"usr/bin/editor\" group=\"editor\" priority=50\n",
            "    dir \"usr/bin\" mode=\"0755\" owner=\"root\" group=\"root\"\n",
            "    file \"usr/bin/tool\" sha256=\"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\" size=42 mode=\"0755\" owner=\"root\" group=\"root\" facet=\"devel\"\n",
            "    symlink \"usr/bin/t\" target=\"tool\" owner=\"root\" group=\"root\"\n",
            "    hardlink \"usr/bin/t2\" target=\"usr/bin/tool\"\n",
            "}\n",
        );
        // Direct parser must match full DOM parser identically.
        let direct =
            parse_manifest_direct(rich).expect("direct parser accepted canonical manifest");
        let (dom, _) = super::super::parse_package(rich, |_| Ok(false), None).expect("DOM parser");
        assert_eq!(direct, dom);

        // Direct canonical writer must match KdlDocument -> canonical::write byte-for-byte.
        let written = write_manifest_direct(&direct);
        let reparsed_doc = KdlDocument::parse_v2(&written).expect("kdl parse of direct output");
        assert_eq!(write(&reparsed_doc).unwrap(), written);
        assert_eq!(parse_manifest_direct(&written).unwrap(), direct);

        // Duplicate properties must be rejected by direct parser (matching DOM).
        let dup_prop = rich.replace(
            "mode=\"0755\" owner=\"root\"",
            "mode=\"0755\" mode=\"0644\" owner=\"root\"",
        );
        assert!(parse_manifest_direct(&dup_prop).is_none());
        assert!(super::super::parse_package(&dup_prop, |_| Ok(false), None).is_err());

        // Differential fuzz over mutated manifests: whenever parse_manifest_direct
        // returns Some(m), the DOM parser must return Ok((m, _)) with equal Manifest.
        let mut mutator = crate::test_support::Mutator::new(42);
        let mut direct_hits = 0usize;
        for _ in 0..10_000 {
            let bytes = mutator.mutate(written.as_bytes());
            if let Ok(text) = std::str::from_utf8(&bytes)
                && let Some(m) = parse_manifest_direct(text)
            {
                let (dom_m, _) = super::super::parse_package(text, |_| Ok(false), None)
                    .unwrap_or_else(|e| panic!("DOM rejected what direct accepted: {e:#}\n{text}"));
                assert_eq!(m, dom_m, "direct vs DOM mismatch on:\n{text}");
                direct_hits += 1;
            }
        }
        assert!(
            direct_hits > 10,
            "expected direct parser hits: {direct_hits}"
        );
    }
}
