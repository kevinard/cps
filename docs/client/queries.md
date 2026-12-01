# Find and inspect packages

[Documentation](../README.md) · [Clients](README.md)

Query commands inspect installed packages and local or cached catalogs without
changing the system. Omit `--root` on a running system, pass `--root DIR` for an
inactive image, and add `--json` to any query for scripts (see
[JSON output](../reference/json.md) and the command man pages in
[CLI reference](../reference/README.md)).

## On this page

- [List, search, and show packages](#list-search-and-show-packages)
- [Find which package ships a file](#find-which-package-ships-a-file)
- [Ownership, contents, and dependencies](#ownership-contents-and-dependencies)
- [Mark local requests](#mark-local-requests)
- [Package selectors and versions](#package-selectors-and-versions)

## List, search, and show packages

```sh
cps list
cps list 'lib*' editor
cps list --available
cps search htop
cps info apps/htop
```

`cps list` shows installed packages and whether each was explicitly requested or
installed automatically. Glob patterns (`*`, `?`) match either the full name or
its last segment (`editor` matches `apps/editor`). Useful flags: `--available`
(newest catalog versions), `--all-versions`, `--intent` (local requests vs.
signed profile roles), and `--frozen` (see
[cps-list(1)](../reference/man/cps-list.1)).

`cps search` matches package names and signed summaries case-insensitively (add
`--installed` to search only installed packages). `cps info` shows metadata for
the installed version first, or the newest available version if not installed
(pass `--available` for both or `--manifest` for the full KDL manifest).

To check which publisher and version CPS would select — including catalog pins,
freezes, profile rules, and build-trust checks — run `cps policy`:

```sh
cps policy --probe apps/htop@1.0.0-0
```

`--probe` runs the install planner for that selector to verify it can be
installed. (For why a full upgrade held a package back, use
`sudo cps upgrade --check --explain NAME`.)

## Find which package ships a file

Pass an exact basename or path (with or without a leading `/`) to search
available packages across trusted publishers:

```sh
cps search --file htop
cps search --file /usr/bin/htop
```

CPS checks the newest version matching your image's architecture, facets, and
profile pins, and exits with status `3` if nothing matches (see
[exit statuses](../reference/exit-status.md)). It reads cached or local
manifests, so it works even with an index-only mirror cache. If a publisher
enables a [catalog file index](../publisher/publishing.md#enable-catalog-file-indexes),
lookups skip opening unrelated manifests automatically.

## Ownership, contents, and dependencies

These five commands work completely offline against your committed image
database:

```sh
cps owner /usr/bin/htop
cps contents apps/htop
cps deps apps/htop
cps rdeps library/ncurses
cps why library/ncurses
```

- `cps owner PATH` prints every installed package owning that exact path (exits
  `3` if unowned, including implicit parent directories).
- `cps contents SELECTOR` lists the sorted root-relative paths owned by an
  installed package according to committed metadata.
- `cps deps` and `cps rdeps` show direct installed dependencies and reverse
  dependencies (including `require-any`, capabilities, and active conditionals).
- `cps why` explains why a package is installed: explicit request, signed
  profile role, direct dependents, recommenders, and a shortest requirement
  chain back to a local request or profile root.

## Mark local requests

Keep a package that was pulled in as a dependency, or release a local request so
`cps autoremove` (or a profile update) can remove it once nothing needs it:

```sh
sudo cps mark explicit library/sqlite
sudo cps mark automatic library/sqlite
```

Both work offline without touching files on disk. Marking a signed profile root
as `automatic` still keeps it installed while the profile requires it.

## Package selectors and versions

Commands that take a package selector accept any level of specificity:

| Selector | Selects |
| --- | --- |
| `apps/htop` | The package from the first publisher in search order offering it |
| `apps/htop@1.0.0-0` | That version, keeping publisher search order |
| `cps://canopa/apps/htop` | The package from the `canopa` publisher |
| `cps://canopa/apps/htop@1.0.0-0` | One exact package ID (publisher, name, and version) |

CPS compares versions using dpkg rules in the order **epoch**, **release**, and
**revision** (`1.0~rc1` < `1.0-rc1` < `1.0` < `1.0.1`; `2.0.0`, `2.0.0-0`, and
`0:02.0.0` represent the same release). Planning commands (`install`, `freeze`,
`mark`) match by **release meaning**, whereas query commands and
`install --build-deps` match the **exact recorded spelling** — and single-package
commands like `remove` and `repair` accept bare package names only. Plans never
swap an installed package to a different spelling of the same release unless you
ask for it explicitly.

For the full version and constraint grammar, see
[Versions](../maintainer/manifests.md#versions) and
[Version constraints](../maintainer/manifests.md#version-constraints).
