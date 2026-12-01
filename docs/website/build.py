#!/usr/bin/env python3
"""Build the CPS manual and CLI man pages as a static website."""

import argparse
from dataclasses import dataclass
from html import escape
from html.parser import HTMLParser
import json
import os
from pathlib import Path
import re
import shutil
from string import Template
from urllib.parse import quote, unquote, urlsplit, urlunsplit
import xml.etree.ElementTree as ET

from markdown import Markdown
from markdown.treeprocessors import Treeprocessor


DOCS = Path(__file__).resolve().parents[1]
ROOT = DOCS.parent
ASSETS = Path(__file__).resolve().parent
DEFAULT_REPOSITORY = "https://github.com/kevinard/cps"
DEFAULT_BRANCH = "main"
SITE_MARKER = ".cps-docs-site"

GROUPS = {
    "Start here": ("", ["README.md", "quickstart.md", "features.md", "concepts.md"]),
    "Setup guides": ("setups", None),
    "Clients": ("client", None),
    "Package maintainers": ("maintainer", None),
    "Publishers": ("publisher", None),
    "Developers": ("developer", None),
    "Reference": ("reference", None),
}

MAN_LINK_RE = re.compile(r"\b(cps(?:-[a-z0-9-]+)?)\(1\)")
BLOCK_TAGS = {
    "p", "li", "dt", "dd", "tr", "td", "th", "pre", "blockquote",
    "h1", "h2", "h3", "h4", "h5", "h6", "div", "section", "article", "br", "summary",
}

SH_TOKEN_RE = re.compile(
    r"(?P<comment>#[^\n]*)"
    r"|(?P<string>'[^']*'|\"(?:\\.|[^\"\\])*\")"
    r"|(?P<var>\$\{[A-Za-z0-9_:-]+\}|\$[A-Za-z_][A-Za-z0-9_]*)"
    r"|(?P<flag>(?<=\s)--?[A-Za-z0-9][A-Za-z0-9-]*)"
    r"|(?P<cmd>(?:^|[;&|]\s*)(?:sudo\s+)?(?:cps|cargo|openssl|systemctl|btrfs|mount|umount|mkdir|cat|printf|python3|bash|git|nginx|tuftool|mkfs\.fat|mkfs\.btrfs|sfdisk|mcopy|mmd|dd|truncate|install|man|journalctl|ssh-keygen|gpg|bootctl|sbctl|make|cc|tar|cd|export|umask)\b)"
    ,
    re.MULTILINE,
)

KDL_TOKEN_RE = re.compile(
    r"(?P<comment>//[^\n]*)"
    r"|(?P<string>\"\"\"[\s\S]*?\"\"\"|\"(?:\\.|[^\"\\])*\")"
    r"|(?P<bool>#(?:true|false|null)\b)"
    r"|(?P<prop>\b[A-Za-z_][A-Za-z0-9_.-]*(?==))"
    r"|(?P<num>\b-?\d+\b)"
    r"|(?P<kw>^\s*[A-Za-z_][A-Za-z0-9_-]*)"
    ,
    re.MULTILINE,
)

JSON_TOKEN_RE = re.compile(
    r"(?P<prop>\"(?:\\.|[^\"\\])*\"(?=\s*:))"
    r"|(?P<string>\"(?:\\.|[^\"\\])*\")"
    r"|(?P<bool>\b(?:true|false|null)\b)"
    r"|(?P<num>-?\b\d+(?:\.\d+)?\b)"
)

INI_TOKEN_RE = re.compile(
    r"(?P<comment>[#;][^\n]*)"
    r"|(?P<kw>^\[[^\]]+\])"
    r"|(?P<prop>^[A-Za-z0-9_.-]+(?==))"
    ,
    re.MULTILINE,
)


def highlight_code_text(text, lang):
    lang = (lang or "").lower().strip()
    if lang in ("sh", "bash", "shell"):
        pattern = SH_TOKEN_RE
    elif lang == "kdl":
        pattern = KDL_TOKEN_RE
    elif lang == "json":
        pattern = JSON_TOKEN_RE
    elif lang in ("ini", "systemd"):
        pattern = INI_TOKEN_RE
    else:
        return escape(text)

    out = []
    pos = 0
    for match in pattern.finditer(text):
        start, end = match.span()
        if start > pos:
            out.append(escape(text[pos:start]))
        kind = match.lastgroup
        raw = match.group(0)
        if kind == "kw" and lang == "kdl":
            leading = len(raw) - len(raw.lstrip())
            out.append(escape(raw[:leading]))
            out.append(f'<span class="tok-kw">{escape(raw[leading:])}</span>')
        else:
            out.append(f'<span class="tok-{kind}">{escape(raw)}</span>')
        pos = end
    if pos < len(text):
        out.append(escape(text[pos:]))
    return "".join(out)


CODE_BLOCK_RE = re.compile(
    r'<pre><code(?: class="language-([A-Za-z0-9_-]+)")?>([\s\S]*?)</code></pre>'
)


def highlight_html_code_blocks(html):
    def unescape_html(text):
        return (
            text.replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", '"')
            .replace("&#x27;", "'")
            .replace("&amp;", "&")
        )

    def replace(match):
        lang = match.group(1) or ""
        body = unescape_html(match.group(2))
        highlighted = highlight_code_text(body, lang)
        cls = f' class="language-{escape(lang)}"' if lang else ""
        return f"<pre><code{cls}>{highlighted}</code></pre>"

    return CODE_BLOCK_RE.sub(replace, html)


def relative_link(source, destination):
    return quote(os.path.relpath(destination, source.parent), safe="/")


def github_slug(title, separator="-"):
    return "".join(
        separator if char == " " else char
        for char in title.lower()
        if char.isalnum() or char in " _-"
    )


def unique_slug(title, used):
    base = github_slug(title, "-") or "section"
    candidate = base
    index = 1
    while candidate in used:
        candidate = f"{base}-{index}"
        index += 1
    used.add(candidate)
    return candidate


@dataclass
class Page:
    title: str
    html: str
    headings: list
    search_entries: list
    section: str


class SearchSections(HTMLParser):
    """Index rendered text by heading without splitting words across inline tags."""

    def __init__(self):
        super().__init__()
        self.sections = [([], "", [])]
        self.in_heading = False
        self.skip_depth = 0

    def handle_starttag(self, tag, attrs):
        attr_map = dict(attrs)
        if tag == "h1" or "heading-anchor" in attr_map.get("class", "").split():
            self.skip_depth += 1
            return
        if self.skip_depth:
            self.skip_depth += 1
            return
        if tag in ("h2", "h3", "h4"):
            self.sections.append(([], attr_map.get("id", ""), []))
            self.in_heading = True
        elif tag in BLOCK_TAGS:
            self.sections[-1][2].append(" ")

    def handle_endtag(self, tag):
        if self.skip_depth:
            self.skip_depth -= 1
            return
        if tag in ("h2", "h3", "h4"):
            self.in_heading = False
        elif tag in BLOCK_TAGS:
            self.sections[-1][2].append(" ")

    def handle_data(self, data):
        if self.skip_depth:
            return
        heading, _, body = self.sections[-1]
        (heading if self.in_heading else body).append(data)

    def entries(self):
        for heading, fragment, body in self.sections:
            heading_text = " ".join("".join(heading).split())
            body_text = " ".join("".join(body).split())
            if heading_text or body_text:
                yield heading_text, fragment, body_text


def add_heading_anchors(root):
    for element in root.iter():
        if element.tag in ("h2", "h3", "h4") and element.get("id"):
            anchor = ET.SubElement(
                element,
                "a",
                {
                    "class": "heading-anchor",
                    "href": f"#{element.get('id')}",
                    "aria-label": f"Link to {''.join(element.itertext()).strip()}",
                },
            )
            anchor.text = "#"


def style_callouts(root):
    for quote_el in root.iter("blockquote"):
        first_p = quote_el.find("p")
        if first_p is None:
            continue
        strong = first_p.find("strong")
        if strong is None or (first_p.text and first_p.text.strip()):
            continue
        label = "".join(strong.itertext()).strip().lower()
        if label.startswith(("warning", "caution", "important", "watch out", "security")):
            kind = "callout-warning"
        elif label.startswith(("tip", "best practice", "new to")):
            kind = "callout-tip"
        else:
            kind = "callout-note"
        quote_el.set("class", f"callout {kind}")


def upgrade_overview_card_lists(root):
    """Turn '[Title](href) — short description' bullet lists on overview pages into clickable cards."""
    for ul in list(root):
        if ul.tag != "ul":
            continue
        items = list(ul)
        if len(items) < 2:
            continue
        card_data = []
        valid = True
        for li in items:
            if li.tag != "li":
                valid = False
                break
            container = li
            if len(li) == 1 and li[0].tag == "p" and not (li.text and li.text.strip()):
                container = li[0]
            if container.text and container.text.strip():
                valid = False
                break
            if len(container) < 1:
                valid = False
                break
            first = container[0]
            link = first
            if first.tag == "strong" and len(first) == 1 and first[0].tag == "a":
                link = first[0]
            elif first.tag != "a":
                valid = False
                break
            href = link.get("href", "")
            title = "".join(link.itertext()).strip()
            tail_parts = []
            if first.tail:
                tail_parts.append(first.tail)
            for sibling in list(container)[1:]:
                tail_parts.append("".join(sibling.itertext()))
                if sibling.tail:
                    tail_parts.append(sibling.tail)
            desc = "".join(tail_parts).strip()
            for sep in ("—", "–", "-", ":"):
                if desc.startswith(sep):
                    desc = desc[len(sep):].strip()
                    break
            if not title or not href or not desc:
                valid = False
                break
            card_data.append((href, title, desc))
        if not valid:
            continue
        ul.set("class", "card-grid")
        ul.clear()
        ul.set("class", "card-grid")
        for href, title, desc in card_data:
            li = ET.SubElement(ul, "li")
            a = ET.SubElement(li, "a", {"class": "nav-card", "href": href})
            title_span = ET.SubElement(a, "span", {"class": "nav-card-title"})
            title_span.text = title
            desc_span = ET.SubElement(a, "span", {"class": "nav-card-desc"})
            desc_span.text = desc


class SiteLinks(Treeprocessor):
    def __init__(self, markdown, source, output, routes, repository, branch):
        super().__init__(markdown)
        self.source = source
        self.output = output
        self.routes = routes
        self.repository = repository.rstrip("/")
        self.branch = branch
        self.internal_links = []
        self.title = ""
        self.anchors = set()

    def run(self, root):
        heading = root.find("h1")
        if heading is None:
            raise ValueError(f"{self.source}: expected an H1")
        self.title = "".join(heading.itertext())

        # The site shell supplies navigation for Markdown readers' breadcrumbs.
        children = list(root)
        if len(children) > 1 and children[1].tag == "p":
            first_link = children[1].find("a")
            if first_link is not None and first_link.text in ("Documentation", "Project README"):
                root.remove(children[1])
        children = list(root)
        for heading_el, listing in zip(children, children[1:]):
            if heading_el.tag == "h2" and heading_el.text == "On this page" and listing.tag == "ul":
                root.remove(heading_el)
                root.remove(listing)
                toc = self.md.toc_tokens[0]["children"]
                toc[:] = [item for item in toc if item["id"] != "on-this-page"]
                break
        self.anchors = {element.get("id") for element in root.iter() if element.get("id")}

        for link in root.iter("a"):
            href = link.get("href", "")
            url = urlsplit(href)
            if url.scheme or url.netloc:
                continue
            target = (self.source.parent / unquote(url.path)).resolve() if url.path else self.source
            if target in self.routes:
                destination = self.routes[target]
                self.internal_links.append((destination, unquote(url.fragment)))
                path = relative_link(self.output, destination) if url.path else ""
            else:
                if not target.exists() or not target.is_relative_to(ROOT):
                    raise ValueError(f"{self.source.relative_to(ROOT)}: unresolved link {href}")
                kind = "tree" if target.is_dir() else "blob"
                path = f"{self.repository}/{kind}/{quote(self.branch, safe='/')}/{quote(target.relative_to(ROOT).as_posix())}"
            link.set("href", urlunsplit(url._replace(path=path)))

        if self.source.name in ("README.md", "features.md") and self.source.parent != DOCS / "reference":
            upgrade_overview_card_lists(root)

        add_heading_anchors(root)
        style_callouts(root)
        return root


def unescape_roff(text):
    text = text.replace(r"\&", "")
    text = text.replace(r"\-", "-")
    text = text.replace(r"\(dq", '"')
    text = text.replace(r"\e", "\\")
    return text


def link_man_refs(escaped_html, known_man_names):
    def replace(match):
        name = match.group(1)
        if name in known_man_names:
            return f'<a href="{escape(name)}.html">{escape(name)}(1)</a>'
        return match.group(0)

    return MAN_LINK_RE.sub(replace, escaped_html)


def parse_two_arg_macro(rest):
    parts = rest.strip().split(" ", 1)
    first = parts[0].strip('"') if parts else ""
    second = parts[1].strip('"') if len(parts) > 1 else ""
    return unescape_roff(first), unescape_roff(second)


def render_man_inline(text, known_man_names):
    return link_man_refs(escape(unescape_roff(text)), known_man_names)


def render_man_page(source, known_man_names):
    """Convert a generate-man.py section 1 roff file into site HTML and outline tokens."""
    raw_lines = source.read_text(encoding="utf-8").splitlines()
    stem = source.stem
    title = f"{stem}(1)"
    summary = ""
    parts = []
    headings = []
    used_ids = set()
    current_h2 = None

    in_dl = False
    in_dd = False
    in_p = False
    in_ex = False
    ex_lines = []
    in_synopsis = False
    in_name = False
    expect_tp_term = False

    def close_p():
        nonlocal in_p
        if in_p:
            parts.append("</p>")
            in_p = False

    def close_dd():
        nonlocal in_dd
        if in_dd:
            parts.append("</dd>")
            in_dd = False

    def close_dl():
        nonlocal in_dl
        close_dd()
        if in_dl:
            parts.append("</dl>")
            in_dl = False

    def open_p():
        nonlocal in_p
        if not in_p and not in_dd:
            parts.append("<p>")
            in_p = True

    def append_inline(snippet):
        if expect_tp_term:
            return
        if in_dd:
            if parts and not parts[-1].endswith(("<dd>", " ")):
                parts.append(" ")
            parts.append(snippet)
        else:
            open_p()
            if parts and not parts[-1].endswith(("<p>", " ")):
                parts.append(" ")
            parts.append(snippet)

    for line in raw_lines:
        if line.startswith('.\\"'):
            continue
        if in_ex:
            if line == ".EE":
                code = highlight_code_text("\n".join(unescape_roff(item) for item in ex_lines), "sh")
                parts.append(f'<pre><code class="language-sh">{code}</code></pre>')
                ex_lines = []
                in_ex = False
            else:
                ex_lines.append(line)
            continue

        if line.startswith(".TH "):
            continue
        if line.startswith(".SH "):
            close_p()
            close_dl()
            in_synopsis = False
            in_name = False
            expect_tp_term = False
            heading = unescape_roff(line[4:].strip().strip('"'))
            if heading == "NAME":
                in_name = True
                continue
            label = heading.title() if heading.isupper() else heading
            if heading == "SYNOPSIS":
                in_synopsis = True
            slug = unique_slug(label, used_ids)
            current_h2 = {"id": slug, "name": escape(label), "children": []}
            headings.append(current_h2)
            parts.append(
                f'<h2 id="{escape(slug)}">{escape(label)}'
                f'<a class="heading-anchor" href="#{escape(slug)}" '
                f'aria-label="Link to {escape(label)}">#</a></h2>'
            )
            continue
        if line.startswith(".SS "):
            close_p()
            close_dl()
            in_synopsis = False
            expect_tp_term = False
            heading = unescape_roff(line[4:].strip().strip('"'))
            slug = unique_slug(heading, used_ids)
            node = {"id": slug, "name": escape(heading), "children": []}
            if current_h2 is not None:
                current_h2["children"].append(node)
            else:
                headings.append(node)
            parts.append(
                f'<h3 id="{escape(slug)}">{escape(heading)}'
                f'<a class="heading-anchor" href="#{escape(slug)}" '
                f'aria-label="Link to {escape(heading)}">#</a></h3>'
            )
            continue
        if line.startswith(".HP "):
            continue
        if line == ".EX":
            close_p()
            close_dl()
            in_ex = True
            ex_lines = []
            continue
        if line == ".TP":
            close_p()
            close_dd()
            if not in_dl:
                parts.append('<dl class="man-dl">')
                in_dl = True
            expect_tp_term = True
            continue
        if line == ".PP":
            close_p()
            close_dl()
            expect_tp_term = False
            continue
        if line.startswith(".B "):
            raw = unescape_roff(line[3:].strip())
            if in_synopsis:
                parts.append(f'<pre class="man-synopsis"><code>{escape(raw)}</code></pre>')
                continue
            if expect_tp_term:
                term_html = link_man_refs(escape(raw), known_man_names)
                parts.append(f"<dt><code>{term_html}</code></dt><dd>")
                expect_tp_term = False
                in_dd = True
                continue
            if not in_p and not in_dd and raw in ("Arguments", "Options", "Commands", "Examples"):
                parts.append(f'<p class="man-subheading"><strong>{escape(raw)}</strong></p>')
                continue
            if not in_p and not in_dd and raw.startswith("cps "):
                parts.append(f'<pre class="man-synopsis"><code>{escape(raw)}</code></pre>')
                continue
            if not in_p and not in_dd and (raw.startswith("-") or raw.startswith("<")):
                parts.append(f"<p><code>{escape(raw)}</code></p>")
                continue
            append_inline(f"<code>{link_man_refs(escape(raw), known_man_names)}</code>")
            continue
        if line.startswith(".I "):
            raw = unescape_roff(line[3:].strip())
            if expect_tp_term:
                parts.append(f"<dt><code>{escape(raw)}</code></dt><dd>")
                expect_tp_term = False
                in_dd = True
            else:
                append_inline(f"<code>{escape(raw)}</code>")
            continue
        if line.startswith(".IR "):
            first, second = parse_two_arg_macro(line[4:])
            append_inline(f"<code>{escape(first)}</code>{escape(second)}")
            continue
        if line.startswith(".BR "):
            first, second = parse_two_arg_macro(line[4:])
            if second.startswith("(1)") and first in known_man_names:
                tail = second[3:]
                append_inline(f'<a href="{escape(first)}.html">{escape(first)}(1)</a>{escape(tail)}')
            else:
                append_inline(f"<code>{escape(first)}</code>{escape(second)}")
            continue

        if in_name:
            cleaned = unescape_roff(line)
            if " - " in cleaned:
                cmd_name, _, desc = cleaned.partition(" - ")
                title = f"{cmd_name.strip()}(1)"
                summary = desc.strip()
            continue

        if expect_tp_term:
            parts.append(f"<dt>{render_man_inline(line, known_man_names)}</dt><dd>")
            expect_tp_term = False
            in_dd = True
            continue

        append_inline(render_man_inline(line, known_man_names))

    close_p()
    close_dl()

    intro = f'<p class="man-summary">{escape(summary)}</p>' if summary else ""
    body_html = f"<h1>{escape(title)}</h1>\n{intro}\n" + "\n".join(parts)
    search_sections = SearchSections()
    search_sections.feed(body_html)
    search_sections.close()
    anchors = {item["id"] for item in headings}
    for item in headings:
        anchors.update(child["id"] for child in item["children"])
    return Page(title, body_html, headings, list(search_sections.entries()), "CLI Manual"), anchors


def headings_html(items):
    return "<ul>" + "".join(
        f'<li><a href="#{escape(item["id"])}">{item["name"]}</a>'
        f'{headings_html(item["children"]) if item["children"] else ""}</li>'
        for item in items
    ) + "</ul>"


def group_chapters():
    ordered = []
    for label, (directory, files) in GROUPS.items():
        if files is None:
            contents = DOCS / directory
            chapters = sorted(path for path in contents.glob("*.md") if path.name != "README.md")
            chapters.insert(0, contents / "README.md")
        else:
            chapters = [DOCS / name for name in files]
        ordered.append((label, directory, chapters))
    return ordered


def navigation(output, pages, routes, man_index_path):
    groups = []
    for label, directory, chapters in group_chapters():
        items = list(chapters)
        if label == "Reference" and man_index_path in routes:
            items.append(man_index_path)
        links = []
        for path in items:
            destination = routes[path]
            active = ' aria-current="page"' if destination == output else ""
            if path == DOCS / "README.md":
                title = "Home"
            elif path.name == "README.md":
                title = "Overview"
            elif path == man_index_path:
                title = "Man pages — cps(1)"
            else:
                title = pages[path].title
            links.append(f'<li><a href="{relative_link(output, destination)}"{active}>{escape(title)}</a></li>')
        is_man_subpage = label == "Reference" and len(output.parts) >= 2 and output.parts[:2] == ("reference", "man")
        active_group = output in (routes[path] for path in items) or is_man_subpage
        expanded = " open" if active_group or (output == Path("index.html") and not directory) else ""
        groups.append(f"<details{expanded}><summary>{label}</summary><ul>{''.join(links)}</ul></details>")
    return "\n".join(groups)


def pager_html(source, output, sequence, pages, routes):
    if source not in sequence:
        if len(output.parts) >= 2 and output.parts[:2] == ("reference", "man"):
            ref_home = relative_link(output, Path("reference/index.html"))
            man_home = relative_link(output, Path("reference/man/cps.html"))
            back_man = (
                ""
                if output == Path("reference/man/cps.html")
                else f'<a class="pager-link next" href="{man_home}"><span>Manual index</span><strong>cps(1) →</strong></a>'
            )
            return (
                '<nav class="pager" aria-label="Page navigation">'
                f'<a class="pager-link prev" href="{ref_home}"><span>Back to</span><strong>← CLI reference</strong></a>'
                f"{back_man}</nav>"
            )
        return ""
    idx = sequence.index(source)
    prev_html = ""
    next_html = ""
    if idx > 0:
        prev_src = sequence[idx - 1]
        prev_title = "Home" if prev_src == DOCS / "README.md" else pages[prev_src].title
        prev_html = (
            f'<a class="pager-link prev" href="{relative_link(output, routes[prev_src])}">'
            f"<span>Previous</span><strong>← {escape(prev_title)}</strong></a>"
        )
    if idx + 1 < len(sequence):
        next_src = sequence[idx + 1]
        next_title = pages[next_src].title
        next_html = (
            f'<a class="pager-link next" href="{relative_link(output, routes[next_src])}">'
            f"<span>Next</span><strong>{escape(next_title)} →</strong></a>"
        )
    return f'<nav class="pager" aria-label="Chapter navigation">{prev_html}{next_html}</nav>'


def clean_previous_build(destination):
    """Remove prior build output only when destination was created by this script."""
    marker = destination / SITE_MARKER
    if destination.exists() and marker.is_file():
        for entry in list(destination.iterdir()):
            if entry.is_dir():
                shutil.rmtree(entry)
            else:
                entry.unlink()


def build(destination, repository=DEFAULT_REPOSITORY, branch=DEFAULT_BRANCH):
    sources = sorted(DOCS.rglob("*.md"))
    routes = {
        path: path.relative_to(DOCS).with_name(
            "index.html" if path.name == "README.md" else f"{path.stem}.html"
        )
        for path in sources
    }
    man_pages = sorted((DOCS / "reference" / "man").glob("*.1"))
    known_man_names = {path.stem for path in man_pages}
    routes.update({path: path.relative_to(DOCS).with_suffix(".html") for path in man_pages})

    pages, links, anchors = {}, {}, {}
    for source in sources:
        output = routes[source]
        md = Markdown(
            extensions=["fenced_code", "tables", "toc", "md_in_html"],
            extension_configs={"toc": {"slugify": github_slug}},
        )
        reader = SiteLinks(md, source, output, routes, repository, branch)
        md.treeprocessors.register(reader, "site-links", 0)
        html = highlight_html_code_blocks(md.convert(source.read_text(encoding="utf-8")))
        search_sections = SearchSections()
        search_sections.feed(html)
        search_sections.close()
        section = next(
            (name for name, (directory, _) in GROUPS.items() if directory and directory == output.parts[0]),
            "Start here",
        )
        pages[source] = Page(
            reader.title, html, md.toc_tokens[0]["children"], list(search_sections.entries()), section
        )
        links[source] = reader.internal_links
        anchors[output] = reader.anchors

    for path in man_pages:
        output = routes[path]
        page, man_anchors = render_man_page(path, known_man_names)
        pages[path] = page
        anchors[output] = man_anchors

    for source, targets in links.items():
        for target, fragment in targets:
            if fragment and fragment not in anchors.get(target, ()):
                raise ValueError(f"{source.relative_to(ROOT)}: unknown anchor {target}#{fragment}")

    sequence = [path for _, _, chapters in group_chapters() for path in chapters]
    man_index_path = DOCS / "reference" / "man" / "cps.1"

    clean_previous_build(destination)
    destination.mkdir(parents=True, exist_ok=True)
    template = Template((ASSETS / "page.html").read_text(encoding="utf-8"))
    search = []

    for source, page in pages.items():
        output = routes[source]
        current = output.as_posix()
        if page.headings:
            toc_markup = headings_html(page.headings)
            compact_outline = (
                '<details class="compact-outline">'
                f"<summary>On this page</summary>{toc_markup}</details>"
            )
            outline = (
                '<aside class="outline">'
                f'<nav aria-label="On this page"><p>On this page</p>{toc_markup}</nav>'
                "</aside>"
            )
        else:
            compact_outline = ""
            outline = ""

        body_class = "page-home" if output == Path("index.html") else (
            "page-man" if len(output.parts) >= 2 and output.parts[:2] == ("reference", "man") else "page-guide"
        )
        values = {
            "title": escape(page.title),
            "section": escape(page.section),
            "body_class": body_class,
            "home": relative_link(output, Path("index.html")),
            "reference": relative_link(output, Path("reference/index.html")),
            "man_index": relative_link(output, Path("reference/man/cps.html")),
            "style": relative_link(output, Path("site.css")),
            "script": relative_link(output, Path("site.js")),
            "index": relative_link(output, Path("search-index.js")),
            "navigation": navigation(output, pages, routes, man_index_path),
            "compact_outline": compact_outline,
            "outline": outline,
            "content": page.html,
            "pager": pager_html(source, output, sequence, pages, routes),
            "repository": escape(repository),
        }
        target = destination / output
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(template.substitute(values), encoding="utf-8")
        for heading, fragment, body in page.search_entries:
            search.append([page.title, heading, current + (f"#{fragment}" if fragment else ""), body])

    for name in ("site.css", "site.js"):
        shutil.copyfile(ASSETS / name, destination / name)
    (destination / "search-index.js").write_text(
        f"window.cpsSearch = {json.dumps(search, separators=(',', ':'))};\n",
        encoding="utf-8",
    )
    (destination / SITE_MARKER).write_text("Built by docs/website/build.py\n", encoding="utf-8")
    print(f"Built {len(sources)} guide pages and {len(man_pages)} man pages ({len(pages)} total) in {destination}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, default=ROOT / "target" / "docs")
    parser.add_argument("--repository", default=DEFAULT_REPOSITORY, help="Repository URL for source links")
    parser.add_argument("--branch", default=DEFAULT_BRANCH, help="Git branch for repository blob/tree links")
    args = parser.parse_args()
    build(args.output.resolve(), repository=args.repository, branch=args.branch)
