# Find and inspect packages

[Documentation](../README.md) · [Clients](README.md)

CPS comes with offline and catalog query commands for finding software, checking
which package owns a file, and tracing why a dependency is installed. On a
running system, run them directly without `--root`; pass `--root DIR` whenever
you want to inspect an inactive image instead. Add `--json` to any query
command for scripting.

## On this page

- [List, search, and show packages](#list-search-and-show-packages)
- [Find which package ships a file](#find-which-package-ships-a-file)
- [Ownership, contents, and dependencies](#ownership-contents-and-dependencies)
- [Mark local requests](#mark-local-requests)
- [Package selectors and versions](#package-selectors-and-versions)
  - [How commands match versions](#how-commands-match-versions)
  - [How CPS compares versions](#how-cps-compares-versions)

## List, search, and show packages

Start with `list`, `search`, and `info` to see what is installed or available:

```sh
cps list
cps list 'lib*' editor
cps list --available
cps search htop
cps info apps/htop
```

`cps list` prints installed packages and whether each was requested explicitly
or pulled in as a dependency. You can narrow it with glob patterns (`*` and `?`
match either the full name or its last segment, so `editor` matches
`apps/editor`; unmatched patterns exit with an error). Pass `--available` to
list the newest catalog version of every package (plus `--all-versions` for
every version across every publisher), `--intent` to compare your local
requests against your signed profile's roles, or `--frozen` to view active
[freezes](configuration.md).

`cps search` matches package names and signed summaries case-insensitively (add
`--installed` to search only what is on disk).

`cps info` prints metadata from a package's verified manifest — showing the
installed copy first, or the newest available version if it isn't installed.
Pass `--available` to inspect the catalog version alongside an installed one,
or `--manifest` to print the full KDL manifest. Installed queries work offline;
available queries read your local repository or cache.

To see which publisher and version CPS would pick for a package — along with
catalog pins, freezes, profile rules, and build-trust requirements — run
`cps policy`:

```sh
cps policy --probe apps/htop@1.0.0-0
```

Passing `--probe` runs the normal install planner for that exact selector and
shows whether it can be installed. (To diagnose why a full system upgrade held
a package back, use `sudo cps upgrade --check --explain NAME` instead.)

## Find which package ships a file

If you know a command name or file path and want to find which available
package provides it, pass an exact basename or path (with or without a leading
`/`) to `cps search --file`:

```sh
cps search --file htop
cps search --file /usr/bin/htop
```

CPS checks the newest version of each package for your image's architecture
across every trusted publisher, honoring your facets and profile pins. It
prints the matching package ID and root-relative path, or exits with status `3`
if nothing matches (see [exit statuses](../reference/exit-status.md)). Because
it reads cached or local manifests, it works even with an index-only mirror
cache.

<details markdown="1">
<summary>Speeding up file lookups with a basename index</summary>

Publishers can run `cps repo index-files --repo REPO --key KEY` to attach a
signed basename index to their catalog (subsequent releases regenerate it
automatically). Searches then open only candidate manifests while still
verifying their file actions and digests. Mirror export and sync carry the
index alongside the signed catalog.

</details>

## Ownership, contents, and dependencies

These five commands read your committed image database completely offline and
all accept `--json`:

```sh
cps owner /usr/bin/htop
cps contents apps/htop
cps deps apps/htop
cps rdeps library/ncurses
cps why library/ncurses
```

- `cps owner PATH` prints every installed package ID that owns that exact path
  (shared directories can list multiple owners). It exits with status `3` if no
  package owns the path, including implicit parent directories.
- `cps contents SELECTOR` prints the sorted, root-relative paths owned by an
  installed package from committed metadata (so locally deleted files still
  appear, while files excluded by facets or variants are omitted).
- `cps deps` and `cps rdeps` list direct installed dependencies and reverse
  dependencies, including providers of `require-any`, `require-capability`
  (such as generated `cap/elf/...` shared-library capabilities), and active
  `conditional` requirements.
- `cps why` explains why an installed package is there: your explicit request
  (if any), its role in the signed profile (`root` or `dependency`), direct
  dependents, `Recommended by` entries, and — for dependencies — a shortest
  chain of active requirements back to a local request or profile root.

## Mark local requests

If a package was originally installed as a dependency and you want to keep it
even when nothing else depends on it anymore, mark it explicit:

```sh
sudo cps mark explicit library/sqlite
```

To clear a local request later so `cps autoremove` (or a signed profile update)
can clean it up once nothing requires it, run `sudo cps mark automatic NAME`.
Both commands work offline, accept installed names or package IDs, and never
touch files on disk. Clearing a local request on a signed profile root leaves
it installed, since the profile still protects it.

## Package selectors and versions

Whenever a command accepts a package selector, you can write it as narrowly or
broadly as you need:

| Selector | Selects |
| --- | --- |
| `apps/htop` | The package from the first publisher in search order that offers it |
| `apps/htop@1.0.0-0` | That version, keeping publisher search order |
| `cps://canopa/apps/htop` | The package from the `canopa` publisher |
| `cps://canopa/apps/htop@1.0.0-0` | One exact package ID (publisher, name, and version) |

### How commands match versions

Planning and state-change commands (`install`, `freeze`, `mark`) match versions
by **release meaning**, so `apps/htop@1.0.0` matches a package published as
`1.0.0-0` (preferring the exact spelling if both exist).

Query commands (`info`, `contents`, `deps`, `rdeps`, `why`, `verify`) and
`install --build-deps` match the **exact recorded version spelling**. Commands
that act on a single installed package (`remove`, `repair`,
`facet list --package`, `kernel livepatch apply-package`) accept **bare package
names** only, without `@VERSION` or `cps://`. Freezes record the spelling of
the package they hold, and signed compositions name exact package IDs.

### How CPS compares versions

CPS compares versions by meaning in the order **epoch**, **release**, and
**packaging revision**, following dpkg rules. Omitted epochs and revisions
count as zero, digit runs compare numerically (`rc10` follows `rc2`), `~` sorts
before everything, and `-` followed by a letter marks a pre-release:
`1.0~rc1` < `1.0-rc1` < `1.0` < `1.0.1`, while `2.0.0`, `2.0.0-0`, and
`0:02.0.0` represent the same release.

<details markdown="1">
<summary>Spelling stability and dependency constraints</summary>

- A plan never replaces an installed package with another spelling of the same
  release unless an `@VERSION` selector or a freeze explicitly asks for it.
- Dependency constraints (shown by `cps info`) use the same semantic ordering:
  `>=2.0.0-0` accepts `2.0.0`, and `<2.0.0` rejects `2.0.0-0`.
- For `require-any` dependencies, CPS keeps a compatible installed provider and
  otherwise tries alternatives in the order listed.
- For the full grammar, see [Versions](../maintainer/manifests.md#versions),
  [Version constraints](../maintainer/manifests.md#version-constraints), and
  [Alternatives and conditions](../maintainer/manifests.md#alternatives-and-conditions).

</details>
