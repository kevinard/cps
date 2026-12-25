# Plan builds across recipes

[Documentation](../README.md) · [Package maintainers](README.md)

Once you maintain more than a handful of [build recipes](builds.md), packages depend on each other and a toolchain update or shared-library soname bump can ripple across your tree. CPS includes these commands for working with recipe trees at scale (see [`cps-recipe(1)`](../reference/man/cps-recipe.1)):

| Command | Question it answers |
| --- | --- |
| `cps recipe order` | In what order should I build these recipes so dependencies exist first? |
| `cps recipe rebuilds` | Which packages break or need rebuilding after a library or package changes? |
| `cps recipe repin` | How do I refresh pinned catalog, trust-root, manifest, and source digests in place? |
| `cps recipe show` | What version is each recipe at, and which packages and sources does it have? |
| `cps recipe compare-versions` | Which of two versions do upgrades prefer? |

> **Note:** These commands only plan and edit recipe files; none of them runs builds or publishes packages. Feed their output into `cps build`, `cps publish bundle`, or your CI pipeline, or use [canopa-tools](https://github.com/kevinard/canopa-tools), which builds, publishes, and branches whole recipe repositories with them.

## On this page

- [Order recipe builds](#order-recipe-builds)
- [Plan rebuilds after a change](#plan-rebuilds-after-a-change)
- [Refresh recipe pins](#refresh-recipe-pins)

## Order recipe builds

Before building a tree of recipes from scratch, or after a broad update, run `cps recipe order` to print a deterministic build sequence where every recipe appears after the ones it depends on:

```sh
cps recipe order packaging
cps recipe order --explain packaging/runtime packaging/cps-build.kdl.in
```

Adding `--explain` prints the packages each recipe builds along with the edges that placed it there (pass `--json` for machine-readable output):

```text
packaging/runtime/libseccomp.build.kdl.in
    builds system/libseccomp
packaging/runtime/sqlite.build.kdl.in
    builds system/sqlite
packaging/cps-build.kdl.in
    builds system/cps
    after packaging/runtime/libseccomp.build.kdl.in: system/cps requires system/libseccomp
    after packaging/runtime/sqlite.build.kdl.in: system/cps requires system/sqlite
```

Pointing `cps recipe order` at a directory discovers `.kdl` and `.kdl.in` files with `kind="build-recipe"`, skipping hidden directories and built bundle directories (those containing `manifests/` and `proto/` beside `build.kdl`). Placeholder lines and values in `.in` templates are ignored, and missing manifests fall back to `<file>.in`.

Recipe B is placed after Recipe A when any of three edges exists:

1. Recipe B's `toolchain` block requests a package built by Recipe A (publisher-qualified selectors match only that publisher; [bootstrap requests](builds.md#bootstrap-requests) add no edge).
2. One of Recipe B's packages declares `require` on a package built by Recipe A, or a `require-any` whose first alternative Recipe A builds.
3. One of Recipe B's packages declares `require-capability` matching a `provides` declared in Recipe A.

A `require-any` orders only against its first alternative, the one a toolchain gets unless it names another; a toolchain that names a later alternative orders after it through edge 1. Every capability provider builds before its consumer, while `recommends`, `conditional`, `incorporate`, and `exclude` add no edges. To install a published package's build dependencies directly into a dev image instead, see [`cps install --build-deps`](../client/system.md#install-a-packages-build-dependencies).

> **Warning:** [Generated shared-library capabilities](manifests.md#generated-shared-library-dependencies) come from ELF build outputs, so CPS cannot order recipes from them before building. Add an explicit `require` on a library package whenever its recipe must build first.

Two recipes producing the same package name fail with an error. A dependency cycle also fails and prints every edge in the loop; break toolchain cycles by marking one side's toolchain request with `bootstrap=#true` (see [bootstrap requests](builds.md#bootstrap-requests)).

## Plan rebuilds after a change

When you upgrade a library—especially across a soname bump—run `cps recipe rebuilds` to see every package in your pinned catalogs that breaks or needs rebuilding. It reads only the signed dependency summaries in the catalogs, so it stays fast across an entire distribution:

```sh
cps recipe rebuilds --config image.kdl --catalog "canopa=$canopa_catalog_sha256" \
    --changed system/sqlite@3.55.0-1 --recipes packaging
```

```text
changed cps://canopa/system/sqlite@3.55.0-1 from cps://canopa/system/sqlite@3.54.1-1
    removes cap/elf/x86_64/libsqlite3.so.0
    adds cap/elf/x86_64/libsqlite3.so.1
breaks cps://canopa/system/cps@1.0.0-0
    requires cap/elf/x86_64/libsqlite3.so.0, which system/sqlite no longer provides
    recipe packaging/cps-build.kdl.in
recipe packaging/cps-build.kdl.in
```

Pass `--config` plus one exact `--catalog` digest per publisher, and repeat `--changed` for each updated package (`NAME`, `NAME@VERSION`, or full package ID). CPS compares it against the newest lower version in the catalog and classifies direct dependents into two buckets:

- **`breaks`**: requires a capability that disappeared and cannot be installed alongside the new version—rebuild before publishing.
- **`rebuild`**: declares `require`, `require-any`, `conditional`, or `incorporate` on the changed package (or requires a still-present capability) and should be rebuilt to pick up the update.

Pass `--recipes` to map listed packages to their recipes and emit final `recipe` lines already sorted in [build order](#order-recipe-builds) (`--json` outputs JSON). Because `rebuilds` reports only direct dependents, run it again after publishing your rebuilt packages to confirm no `breaks` remain.

## Refresh recipe pins

Because recipes pin every toolchain catalog, trust root, manifest template, and source file by digest, let `cps recipe repin` refresh them in place instead of editing hashes by hand. Preview changes with `--dry-run`, then apply:

```sh
cps recipe repin --dry-run --toolchain-catalog "seed=$(cat toolchain/current)" packaging
cps recipe repin --toolchain-catalog "seed=$(cat toolchain/current)" \
    --trust-root toolchain.trust.json packaging
cps recipe repin --manifests --local-sources --sources distfiles recipes
```

Pick at least one kind of pin to refresh:

| Option | Rewrites |
| --- | --- |
| `--toolchain-catalog PUBLISHER=SHA256` | `catalog-sha256` of that toolchain publisher (repeatable). |
| `--trust-root PATH` | `key-sha256` of the publisher named in that verified trust-root file (repeatable). |
| `--manifests` | `sha256` of each `manifest` from its template next to the recipe. |
| `--local-sources` | `size` and `sha256` of each `source` found in the recipe's directory (such as checked-in patches). |
| `--sources DIR` | `size` and `sha256` of each `source` found under `DIR` (repeatable, searched after `--local-sources`). |

`repin` works like `updpkgsums`: download or edit the file, then repin from it (you cannot repin from a content-addressed `--source-cache`, which indexes files by their existing pin). CPS touches only the targeted properties—preserving comments, spacing, and `.in` placeholders—and validates every updated file before replacing it atomically.

To catch stale pins in CI without modifying files, pass `--check`; it prints a `stale` line for each out-of-date pin and exits with status `3` ([exit statuses](../reference/exit-status.md)):

```sh
cps recipe repin --check --manifests --local-sources \
    --trust-root seed.trust.json --toolchain-catalog "seed=$seed_catalog" recipes
```

> **Warning:** Repinning changes the recipe's SHA-256 digest. Update the `approve` entries in your [publish policy](../publisher/publishing.md#publishing-policy) and rebuild repinned recipes in build order before publishing. If `key-sha256` changed, the toolchain publisher rotated its trust root—review that change carefully.
