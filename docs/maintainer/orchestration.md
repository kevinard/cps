# Plan builds across recipes

[Documentation](../README.md) · [Package maintainers](README.md)

Once you maintain more than a handful of [build recipes](builds.md), packages start depending on each other, and a single toolchain update or shared-library soname bump can ripple across your tree. CPS includes three planning commands for working with recipe trees at scale:

| Command | Question it answers |
| --- | --- |
| `cps recipe order` | In what order should I build these recipes so dependencies exist first? |
| `cps recipe rebuilds` | Which packages break or need rebuilding after a library or package changes? |
| `cps recipe repin` | How do I refresh pinned catalog, trust-root, manifest, and source digests in place? |

> **Note:** These commands only plan and edit recipe files. None of them runs builds, schedules jobs, or publishes packages. Feed their output into `cps build`, `cps publish bundle`, or your CI pipeline.

## On this page

- [Order recipe builds](#order-recipe-builds)
- [Plan rebuilds after a change](#plan-rebuilds-after-a-change)
- [Refresh recipe pins](#refresh-recipe-pins)

## Order recipe builds

Before building a tree of recipes from scratch, or after a broad update, run `cps recipe order` to get a build sequence where every recipe appears after the ones it depends on:

```sh
cps recipe order packaging
cps recipe order --explain packaging/runtime packaging/cps-build.kdl.in
```

Adding `--explain` prints the packages each recipe builds along with the dependency edges that placed it there:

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

Pass `--json` when you want machine-readable output (it cannot be combined with `--explain`). If you instead want to install a published package's build dependencies directly into a dev image or running system, see [`cps install --build-deps`](../client/system.md#install-a-packages-build-dependencies).

### How CPS discovers recipes

When you point `cps recipe order` at a directory, it walks the tree looking for `.kdl` and `.kdl.in` files whose `schema-version` header has `kind="build-recipe"`. Multi-package recipes count as the producer of every package named in their `manifest` nodes (see [building several packages from one recipe](builds.md#building-several-packages-from-one-recipe)).

<details markdown="1">
<summary>Discovery details for bundles and .in templates</summary>

- Hidden directories and build bundles (directories holding a `build.kdl` copy beside `manifests/` and `proto/`) are skipped automatically unless you pass a bundle's `build.kdl` path directly. That lets you keep each package in its own directory as `build.kdl`.
- In `.in` templates, placeholder lines (such as `@TOOLCHAIN@`) and bare placeholder values (such as `epoch=@EPOCH@`) are ignored. If a referenced manifest file is missing, CPS automatically looks for the same filename with `.in` appended.

</details>

### How ordering edges are computed

Recipe B is placed after Recipe A if any of these three edges exists:

1. Recipe B's `toolchain` block requests a package built by Recipe A. A publisher-qualified selector (such as `cps://seed/build/cc@1.0.0-0`) only matches a manifest from that publisher, and a [bootstrap request](builds.md#bootstrap-requests) matches no recipe.
2. One of Recipe B's packages declares `require` or `require-any` on a package built by Recipe A.
3. One of Recipe B's packages declares `require-capability` matching a `provides` declared in Recipe A.

The ordering is conservative on purpose: every `require-any` alternative and every capability provider builds before its consumer. Toolchain closures are handled transitively through each package's own requirements, ties break by sorted path for deterministic output, and `recommends`, `conditional`, `incorporate`, and `exclude` add no build edges.

> **Warning:** [Generated shared-library capabilities](manifests.md#generated-shared-library-dependencies) come from ELF build outputs, so CPS does not know them before building and cannot order recipes from them. Add an explicit `require` on a library package whenever its recipe must build first. A recipe whose toolchain is a placeholder or whose manifest is generated elsewhere is still ordered, with a warning that its needs or packages are unknown.

### Handling duplicate packages and cycles

Two recipes producing the same package name fail with an error. A dependency cycle also fails, and CPS prints every edge in the loop so you can see where to cut it:

```text
cps: build dependency cycle:
  packaging/gcc.build.kdl follows packaging/glibc.build.kdl: devel/gcc requires system/glibc
  packaging/glibc.build.kdl follows packaging/gcc.build.kdl: toolchain needs devel/gcc
```

To break a toolchain cycle, mark one side's toolchain request with `bootstrap=#true`. That recipe then builds against an earlier build of the package from a pinned catalog (or without it when no catalog offers one yet). See [bootstrap requests](builds.md#bootstrap-requests).

## Plan rebuilds after a change

When you upgrade a library, especially across a soname bump, run `cps recipe rebuilds` to see every package in your pinned catalogs that breaks or needs rebuilding. It reads only the signed dependency summaries in the catalogs rather than every manifest, so it stays fast across an entire distribution.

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

### Step-by-step usage

1. Pass `--config` for the target architecture, publisher order, and local repositories or caches, plus one exact `--catalog` digest per publisher (just like [`cps manifest dependencies`](manifests.md#reviewing-runtime-dependencies)). Like the solver, CPS picks each package name from the first publisher that offers an active version for the target architecture.
2. Repeat `--changed` for each updated package as `NAME`, `NAME@VERSION`, or a full package ID. CPS compares that version (or the newest version) against the newest lower version in the catalog using [version ordering](manifests.md#versions) and lists every added or removed capability.
3. Read the direct dependents in two buckets: `breaks` means the package requires a capability that disappeared and cannot be installed alongside the new version, so rebuild it before publishing; `rebuild` means it declares `require`, `require-any`, `conditional`, or `incorporate` on the changed package (or requires a capability still provided) and should be rebuilt to pick up the update.
4. Pass `--recipes` to map each listed package to its producing recipe and print final `recipe` lines already sorted in [build order](#order-recipe-builds). CPS warns if no recipe produces a listed package, and `--json` switches to machine-readable output.

> **Note:** `cps recipe rebuilds` only reports direct dependents, because rebuilding a package for a compatible change does not automatically force its own dependents to rebuild. After publishing the rebuilt packages, run `cps recipe rebuilds` again to make sure no `breaks` remain.

## Refresh recipe pins

Because recipes pin every toolchain catalog, trust root, manifest template, and source file by digest, updating hashes by hand gets old fast. `cps recipe repin` recomputes whichever pins you ask for and rewrites matching recipes in place.

Preview what will change with `--dry-run`, then apply it:

```sh
cps recipe repin --dry-run --toolchain-catalog "seed=$(cat toolchain/current)" packaging
cps recipe repin --toolchain-catalog "seed=$(cat toolchain/current)" \
    --trust-root toolchain.trust.json packaging
cps recipe repin --manifests --local-sources --sources distfiles recipes
```

```text
repinned recipes/system/sqlite/build.kdl toolchain seed catalog-sha256 3f2a… -> 9c41…
repinned recipes/system/sqlite/build.kdl manifest sqlite.kdl sha256 5be0… -> 0d17…
recipe recipes/system/sqlite/build.kdl sha256 71d0…
```

Pick at least one kind of pin to refresh:

| Option | Rewrites |
| --- | --- |
| `--toolchain-catalog PUBLISHER=SHA256` | `catalog-sha256` of that toolchain publisher. Repeat for each publisher to move. |
| `--trust-root PATH` | `key-sha256` of the toolchain publisher named in the trust root, set to the file's SHA-256 after verifying it as a valid trust root. Repeat for each publisher. |
| `--manifests` | `sha256` of each `manifest`, from the template at its path next to the recipe. |
| `--local-sources` | `size` and `sha256` of each `source` found at its path in the recipe's own directory, such as a checked-in patch. |
| `--sources DIR` | `size` and `sha256` of each `source` found at its path under `DIR` (laid out like `cps build --sources`). Repeat to search several directories in order, after the recipe's directory when combined with `--local-sources`. |

> **Note:** Think of `cps recipe repin` as CPS's equivalent of `updpkgsums`: download or edit a source file, then repin from that file. You cannot repin from a content-addressed `--source-cache`, because the cache looks up files by their existing pin (`cps source fetch` and `cps build` verify cached files against their pins instead). Any selected manifest or source that CPS cannot find is left unchanged with a warning that its pin is unchecked.

### Safe in-place rewrites and CI verification

`cps recipe repin` uses the same recipe discovery as `cps recipe order` and touches only the targeted properties of matching `publisher`, `manifest`, and `source` nodes. Your comments, spacing, and template placeholders like `@CATALOG_SHA256@` stay intact.

To catch stale pins in CI without modifying anything, pass `--check`. It prints a `stale` line for each out-of-date pin and exits with status `3` (see [exit statuses](../reference/exit-status.md)):

```sh
cps recipe repin --check --manifests --local-sources \
    --trust-root seed.trust.json --toolchain-catalog "seed=$seed_catalog" recipes
```

> **Warning:** Repinning changes the recipe's SHA-256 digest. Update the `approve` entries in your [publish policy](../publisher/publishing.md#publishing-policy) and rebuild the repinned recipes in build order before publishing. If `key-sha256` changed, the toolchain publisher rotated its trust root; review that change as carefully as any other trust change.

<details markdown="1">
<summary>Atomic write guarantees and output formats</summary>

- CPS parses and validates every updated file before writing any of them, then replaces each file atomically while keeping its permissions. If a pin cannot be rewritten cleanly (for instance, a node split across multiple lines), CPS fails and modifies nothing.
- Normal runs print a `repinned` line with old and new values for each changed pin, followed by `recipe PATH sha256` with the concrete recipe's new digest. `--dry-run` writes nothing and prints `would repin`.

</details>

### Testing recipe orchestration

Run [`tests/recipe-orchestration.sh`](../../tests/recipe-orchestration.sh) after `cargo build` to test build ordering, cycle reporting, pin refreshes and checks, and a soname rebuild plan.
