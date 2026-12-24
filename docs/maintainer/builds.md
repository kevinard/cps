# Build a package from pinned sources

[Documentation](../README.md) · [Package maintainers](README.md)

CPS build recipes pin every input by cryptographic digest—the signed toolchain catalog and trust root, every manifest template, and every source file—so anyone can reproduce your package offline. When you run `cps build`, CPS materializes that toolchain inside an offline sandbox, runs your build script, expands your templates into explicit manifests, and writes a self-contained **bundle** that a publisher can verify and add to a signed catalog.

Run `cps build` as an unprivileged user on `x86_64` or `AArch64` Linux 5.11+ with unprivileged user namespaces, seccomp, `/usr/bin/bwrap` (Bubblewrap), and a local toolchain repository or cache. See [`cps-build(1)`](../reference/man/cps-build.1) and [Format specifications](../reference/formats.md) for full CLI flags and schema details.

## On this page

- [A first recipe](#a-first-recipe)
- [Recipe structure](#recipe-structure)
- [Collecting installed files](#collecting-installed-files)
- [Building several packages from one recipe](#building-several-packages-from-one-recipe)
- [Stripping and debug information](#stripping-and-debug-information)
- [Parallel jobs](#parallel-jobs)
- [Setting build options](#setting-build-options)
- [Debugging a recipe in its build environment](#debugging-a-recipe-in-its-build-environment)
- [Building with several publishers](#building-with-several-publishers)
- [Bootstrap requests](#bootstrap-requests)
- [The build environment](#the-build-environment)
- [Preparing a source cache](#preparing-a-source-cache)
- [Preparing a snapshot from Git](#preparing-a-snapshot-from-git)
- [Building and publishing with signed evidence](#building-and-publishing-with-signed-evidence)
- [Sizing the build worker](#sizing-the-build-worker)

## A first recipe

A build starts with a **recipe** (`hello.build.kdl`) pinning the toolchain and sources, and a **manifest template** (`hello.kdl`) describing the package it produces:

```kdl
// hello.build.kdl
schema-version 1 kind="build-recipe"
build architecture="x86_64" epoch=1700000000 {
    toolchain solver="sat-v2" {
        publisher "canopa" catalog-sha256="<catalog SHA-256>" key-sha256="<trust root SHA-256>"
        package "devel/base"
    }
    version "1.0.0-1" upstream-version="1.0.0"
    manifest "hello.kdl" sha256="<manifest SHA-256>"
    source "hello.c" sha256="<source SHA-256>" size=123
    script """
    mkdir -p "$DESTDIR/usr/bin"
    cc -ffile-prefix-map=/build=. -Wl,--build-id "$CPS_SOURCES/hello.c" -o "$DESTDIR/usr/bin/hello"
    """
}
```

```kdl
// hello.kdl
schema-version 1 kind="package-manifest"
package "demo/hello" publisher="canopa" summary="Print a greeting" license="MIT" {
    collect "usr/bin/*"
}
```

`catalog-sha256` is the toolchain repository's signed catalog digest (from its `current` file), and `key-sha256` is `sha256sum canopa.trust.json`. Template paths resolve relative to the recipe; source paths resolve relative to `--sources` or your source cache. Refresh digests with [`cps recipe repin`](orchestration.md#refresh-recipe-pins), then build twice in fresh sandboxes with `--check-reproducible` to confirm identical outputs:

```sh
cps recipe repin --manifests --local-sources --trust-root canopa.trust.json hello.build.kdl
cps build --repo toolchain-cache --trust-root canopa.trust.json \
    --sources sources --output hello-build --check-reproducible hello.build.kdl
```

## Recipe structure

Every recipe begins with `schema-version 1 kind="build-recipe"` and one `build` node with `architecture` and `epoch` (fixing `SOURCE_DATE_EPOCH` and output timestamps):

| Node | Meaning |
| --- | --- |
| `toolchain solver="sat-v2"` | Required once. Lists `publisher NAME catalog-sha256=... key-sha256=...` pins, `package` requests (add `bootstrap=#true` for a [bootstrap request](#bootstrap-requests)), and an optional `environment NAME` for [the build environment](#the-build-environment). |
| `manifest PATH sha256=...` | Package template (one per produced package). |
| `version VERSION upstream-version=...` | Optional shared version for every produced package; omit if each template declares its own. |
| `source PATH sha256=... size=...` | Pinned input staged under `$CPS_SOURCES`. Add `url` children to [fetch it](#preparing-a-source-cache). |
| `script """..."""` | Required. Runs with `/bin/sh -eu` in `/build`, umask `022`. |
| `discard PATTERN` | Unclaimed installed paths the build may drop. |
| `strip #false` | Ship ELF objects unstripped (default `#true`). |
| `option NAME DEFAULT` | Configurable [build option](#setting-build-options). |
| `sandbox { allow ... }` | Selectively lifts default sandbox restrictions. |

A **template** is an ordinary package manifest that may omit `version` (when the recipe supplies one) and use `collect` rules; `cps build` always writes fully explicit manifests into the bundle.

### Build script environment and sandbox

Your `script` runs against the read-only toolchain root as UID/GID `1000` (`builder`) on hostname `cps-build`, with `DESTDIR=/out`, `CPS_SOURCES=/sources`, `SOURCE_DATE_EPOCH=<epoch>`, `CPS_BUILD_JOBS`, `MAKEFLAGS=-jN`, `CPS_BUILD_<OPTION>`, `PATH=/usr/bin:/bin`, `HOME=/build/home`, `TMPDIR=/tmp`, `LC_ALL=C`, `LANG=C`, and `TZ=UTC`. A toolchain can add non-overriding defaults in `usr/lib/cps/build-environment` (`NAME=value` lines), and should include `builder` and `localhost` in `/etc/passwd`, `/etc/group`, and `/etc/hosts` if test suites look them up. Toolchain packages cannot ship files inside sandbox mountpoints (`build`, `dev`, `out`, `proc`, `recipe`, `run`, `sources`, `tmp`).

Builds run in private namespaces with loopback-only networking, no Linux capabilities, and UNIX sockets allowed. `/build`, `/tmp`, and `/run` are fresh, empty directories for each run, on the [worker's scratch filesystem](#sizing-the-build-worker). If a build or test suite needs loopback TCP, `ptrace`, `io_uring`, or nested user namespaces, lift only what it needs in a `sandbox` block (part of the signed recipe digest):

```kdl
sandbox {
    allow "socket:inet" "socket:inet6"
    allow "syscall:ptrace"
}
```

| Allowance | Lifts |
| --- | --- |
| `socket:inet`, `socket:inet6` | IPv4 or IPv6 sockets (loopback only). |
| `socket:netlink-route` | Route netlink sockets (for `getifaddrs()`). |
| `syscall:NAME` | One of `bpf`, `perf_event_open`, `userfaultfd`, `add_key`, `keyctl`, `request_key`, `ptrace`, `process_vm_readv`, `process_vm_writev`, `pidfd_getfd`, `io_uring_setup`, `io_uring_enter`, or `io_uring_register`. |
| `user-namespaces` | Creating nested user namespaces for sandboxing test suites. |

## Collecting installed files

Let upstream install into `$DESTDIR` normally (`make DESTDIR="$DESTDIR" install`) and match the outputs with `collect` patterns in your template:

```kdl
// sqlite.build.kdl (inside build { ... })
version "3.54.1-1" upstream-version="3.54.1"
manifest "sqlite.kdl" sha256="<template SHA-256>"
discard "usr/lib/*.la"
discard "usr/share/doc/**"
source "sqlite-autoconf-3540100.tar.gz" size=3332984 sha256="926ef8d3eab93fbf6e06011901273eec076b25594a4e1cdadd50c987f4f6d64e" {
    url "https://www.sqlite.org/2026/sqlite-autoconf-3540100.tar.gz"
}
script """
tar -xzf "$CPS_SOURCES/sqlite-autoconf-3540100.tar.gz"
cd sqlite-autoconf-3540100
./configure --prefix=/usr --disable-static
make && make DESTDIR="$DESTDIR" install
"""
```

```kdl
// sqlite.kdl
schema-version 1 kind="package-manifest"
package "system/sqlite" publisher="canopa" summary="SQL database engine library" license="blessing" homepage="https://www.sqlite.org/" {
    require "system/elf-runtime"
    collect "usr/lib/libsqlite3.so*"
    collect "usr/include/**"
    collect "usr/lib/pkgconfig/*"
}
```

Matched regular files and symlinks become explicit `file` and `symlink` actions (shared inodes with compatible metadata collapse into `hardlink` actions). Explicit actions always take precedence over `collect` rules (so you can pair `collect "usr/bin/*"` with an explicit `file "usr/bin/su" mode="4755"`), and within a template the first matching `collect` rule wins. Directories are never collected automatically; add explicit `dir` actions when a directory needs custom metadata or must exist while empty.

### Patterns

Patterns are root-relative paths with no leading `/`: `**` matches any number of whole components (at least one at the end, so `usr/include/**` matches everything inside `usr/include`, not the directory itself), `*` matches within one component, `?` matches one character, and everything else is literal. `discard` rules and trigger `watch`/`output` patterns use the same syntax.

### Collect rule properties

`collect` accepts `mode` (default `"0755"` if executable, else `"0644"`), `owner`/`group` (default `"root"`), `preserve` (default `#false`), `architecture`/`variant.NAME`, and `facet`. When `facet` is omitted (pass `facet=#null` to ship without a facet), CPS assigns the first matching built-in facet:

| Paths | Built-in facet |
| --- | --- |
| `usr/include/**`, `usr/lib/pkgconfig/**`, `usr/share/pkgconfig/**`, `usr/lib/cmake/**`, `usr/share/aclocal/**` | `devel` |
| A symlink matching `usr/lib/*.so` | `devel` |
| `usr/share/man/**`, `usr/share/info/**`, `usr/share/doc/**` | `doc.man`, `doc.info`, `doc` |
| `usr/lib/debug/**` | `debug.symbols` |
| `usr/share/locale/LANG/**` | `locale.LANG` (lowercased, e.g. `locale.pt_br`) |

### Every installed file needs an owner

Nothing installed into `$DESTDIR` is quietly dropped. Every regular file and symlink must be claimed by exactly one package or matched by a `discard` pattern, or `cps build` fails and lists the unclaimed files. A `collect` rule matching nothing also fails the build, and an explicit `file` action requires a regular file at that path.

> **Warning:** Files or symlinks installed under `$DESTDIR/var` always fail the build because [packages never ship /var](manifests.md#packages-never-ship-var-declare-it-with-tmpfilesd-and-sysusersd). Ship a `tmpfiles.d` rule instead and either stop upstream from writing to `/var` or drop those files with `discard "var/**"`. Empty directories under `$DESTDIR/var` are ignored, and `collect` rules cannot name `var`.

Putting `version` in the recipe keeps upgrades clean: templates omit `version` and `upstream-version`, so bumping a release only edits the recipe without changing template digests. Write `{version}` inside a template's dependency constraints (such as `require "library/liblz" version="={version}"`) to lock sibling packages to the same build.

## Building several packages from one recipe

CPS has no subpackages. When one upstream build produces outputs that should be installed separately or carry different dependencies (like a shared library and its CLI tools), list multiple `manifest` templates in one recipe; clients see ordinary, independent packages. Keep optional files that add no dependencies inside one package as a [facet](manifests.md#choosing-between-a-facet-a-package-and-a-variant).

```kdl
// liblz.kdl
schema-version 1 kind="package-manifest"
package "library/liblz" publisher="canopa" summary="LZ compression library" license="BSD-3-Clause" {
    collect "usr/lib/liblz.so*"
    collect "usr/include/**"
    collect "usr/lib/pkgconfig/*"
}

// lz.kdl
schema-version 1 kind="package-manifest"
package "apps/lz" publisher="canopa" summary="LZ compression tools" license="BSD-3-Clause" {
    require "library/liblz" version="={version}"
    collect "usr/bin/*"
    collect "usr/share/man/**"
}
```

When expanded, `library/liblz` ships its runtime `.so` unconditionally, puts headers, `.pc` files, and the unversioned `.so` link in `devel`, and puts split debug symbols in `debug.symbols`; publication adds the [generated `cap/elf/` dependencies](manifests.md#generated-shared-library-dependencies).

All templates in one recipe must share the same publisher and use unique package names. Two templates cannot claim the same file path (except matching `dir` actions) or ship ELF objects with the same GNU build ID. One attestation covers all produced packages, and `cps publish bundle` publishes them together in one catalog update.

## Stripping and debug information

By default, `cps build` strips native ELF executables, shared objects, relocatable objects, and static archives using the toolchain's `objcopy` inside the sandbox (with no recipe `sandbox` allowances), placing debug info into the same package's `debug.symbols` facet ([debug symbols](manifests.md#example-debug-symbols)):

- **Executables and shared objects** with symbols or DWARF sections must carry a GNU build ID (link with `-Wl,--build-id`, or the build fails). CPS extracts `usr/lib/debug/.build-id/xx/yyyy.debug` and strips the binary in place while preserving the build ID note.
- **Relocatable objects and static archives** keep symbol tables, relocations, and LTO sections for linking. When they contain debug sections, CPS strips them with `objcopy --strip-debug` and writes a compressed delta at `usr/lib/debug/ORIGINAL_PATH.cps-debug` (`facet="debug.symbols"`).

To link against a static library with full debug symbols, enable `debug.symbols` and restore the unstripped archive first (`cps debug restore` verifies the delta and checks the restored SHA-256):

```sh
cps debug restore /usr/lib/libexample.a \
    --symbols /usr/lib/debug/usr/lib/libexample.a.cps-debug \
    --output ./libexample-debug.a
cc -g main.c ./libexample-debug.a -o example
```

Stripping automatically skips scripts, EFI images, foreign-architecture objects, compressed or signed kernel modules (keeping module signatures valid—strip before signing if needed), thin archives, and archives with non-ELF members. Add `strip #false` inside `build` to ship all objects unstripped. Splitting happens at build time, so changing facets never rewrites already-published packages.

## Parallel jobs

CPS passes the worker's job count as `CPS_BUILD_JOBS` and `MAKEFLAGS=-jN`, so plain `make` runs in parallel automatically; pass `$CPS_BUILD_JOBS` explicitly to other build tools (`ninja -j "$CPS_BUILD_JOBS"`, `cargo build --jobs "$CPS_BUILD_JOBS"`). The count comes from `jobs` in [worker configuration](#sizing-the-build-worker) or the CPUs available to CPS, including its cgroup CPU quota.

> **Note:** Job count is a worker property, not a recipe input, and is never recorded in attestations. `--check-reproducible` intentionally runs the second build with a different job count and fails if any output differs. The build option name `JOBS` is reserved.

## Setting build options

Declare configurable knobs with defaults inside `build`—an option named `NAME` is exported as `CPS_BUILD_NAME` and overridden with `--option NAME=VALUE`:

```kdl
option "CFLAGS" "-O2"
script """
make "CFLAGS=$CPS_BUILD_CFLAGS" && make "CFLAGS=$CPS_BUILD_CFLAGS" DESTDIR="$DESTDIR" install
"""
```

Both reproducibility runs use the same effective option values, and CPS writes the effective recipe into `OUTPUT/build.kdl` and signs its digest. Because overriding an option changes the recipe digest, review the effective recipe before approving it for publication.

## Debugging a recipe in its build environment

Drop into an interactive shell or run one command inside the recipe's exact verified toolchain, pinned sources, options, and offline sandbox:

```sh
cps develop --toolchain-config toolchain.kdl --source-cache source-cache --workspace . hello.build.kdl
cps develop --toolchain-config toolchain.kdl --source-cache source-cache --workspace . hello.build.kdl -- make check
```

Without `--workspace DIR` (which bind-mounts `DIR` read-write at `/build/workspace`), you start in fresh scratch space. The recipe's script is at `/recipe/build.sh`, writes to `$DESTDIR` are temporary, and interactive sessions block TTY injection (`TIOCSTI`/`TIOCLINUX`).

### Continuing from a finished build

Some work needs the tree a build left behind, such as a kernel livepatch built against its configured tree. Keep the tree of a successful build, then start sessions from it instead of rebuilding:

```sh
cps build --toolchain-config toolchain.kdl --source-cache source-cache --key builder.der --keep-tree hello.tree --output hello.bundle hello.build.kdl
cps develop --toolchain-config toolchain.kdl --source-cache source-cache --restore-tree hello.tree --builder-key builder-public.der hello.build.kdl
```

Each session gets its own copy at `/build` with the original timestamps (a reflink copy where the filesystem supports it), so the kept tree never changes. CPS only keeps trees on the same filesystem as `TMPDIR`.

The build signs the tree with its `--key`: every path, file content, symlink target, permission, and modification time, together with the effective recipe. Before anything runs, `cps develop` checks the session's copy against that signature and refuses a tree that changed since the build, that another key signed, or that came from another recipe, toolchain, or set of options. This reads the whole tree, once when keeping it and once per session.

In a recipe repository, name the recipe in `repo.kdl` instead:

```kdl
tree publisher="canopa" {
    keep-tree "system/kernel" versions=2
}
```

`cps tree build` then keeps the tree of each version it publishes in `.cache/rolling/trees/system-kernel/VERSION` (`.cache/tracks/TRACK/trees/` on a release track) and removes all but the newest `versions` (default 1). Trees kept before you remove the node stay until you delete them.

## Building with several publishers

When your compiler and base dependencies live in separate signed catalogs, pin each publisher in `toolchain` (unqualified `package` requests resolve from the first pinned publisher offering that name; publisher-qualified requests pick one publisher) and map them in a worker `toolchain.kdl` (relative paths resolve against the config file):

```kdl
// In your recipe
toolchain solver="sat-v2" {
    publisher "canopa" catalog-sha256="<catalog SHA-256>" key-sha256="<trust root SHA-256>"
    publisher "tools" catalog-sha256="<catalog SHA-256>" key-sha256="<trust root SHA-256>"
    package "devel/base"
    package "cps://tools/devel/compiler@1.0.0-0"
}
```

```kdl
// toolchain.kdl
schema-version 1 kind="toolchain-config"
publisher "canopa" { repository "cache/canopa"; trust-root "keys/canopa.trust.json" }
publisher "tools" { repository "cache/tools"; trust-root "keys/tools.trust.json" }
```

> **Warning:** `toolchain.kdl` must list the exact set of publishers pinned by the recipe. CPS rejects a `toolchain-config` containing extra publishers the recipe does not pin, so a shared `CPS_TOOLCHAIN_CONFIG` only matches recipes pinning that exact set.

Busy workers can export `CPS_TOOLCHAIN_CONFIG`, `CPS_SOURCE_CACHE`, and `CPS_WORKER_CONFIG` as defaults for `cps build` and `cps develop` (explicit `--repo`/`--trust-root` or `--sources` flags override them, and CPS never auto-loads config files from the current directory). When a toolchain catalog advances, refresh recipes with [`cps recipe repin --toolchain-catalog`](orchestration.md#refresh-recipe-pins).

> **Warning:** `cps recipe fetch-toolchain` requires `--toolchain-config` explicitly and ignores `CPS_TOOLCHAIN_CONFIG`.

## Bootstrap requests

Break build cycles between core packages (such as a C library and its compiler) by marking one side's toolchain request with `bootstrap=#true`:

```kdl
toolchain solver="sat-v2" {
    publisher "canopa" catalog-sha256="<catalog SHA-256>" key-sha256="<trust root SHA-256>"
    package "devel/base"
    package "library/systemd" bootstrap=#true
}
```

[`cps recipe order`](orchestration.md#order-recipe-builds) ignores bootstrap requests when ordering recipes, and if no pinned catalog offers the package yet, CPS omits it instead of failing (have your script handle both cases, such as with Meson `auto` features). Otherwise it resolves like any unqualified request from the first pinned publisher that has it; omitted bootstrap requests are recorded in the build attestation and re-verified when a publisher sets [`verify-toolchains=#true`](../publisher/publishing.md#publishing-policy).

## The build environment

A toolchain root needs more than tools to run a build script: account files,
a hosts file, or [environment defaults](#build-script-environment-and-sandbox). Those files
belong to the distribution's build setup, not to any tool, and a system
that installs the tools must not receive them. An `environment` node in the
toolchain block names the package that provides them:

```kdl
toolchain solver="sat-v2" {
    publisher "canopa" catalog-sha256="<catalog SHA-256>" key-sha256="<trust root SHA-256>"
    package "build/base"
    environment "build/sandbox"
}
```

The environment resolves like a [bootstrap request](#bootstrap-requests). It
names a package without a publisher or version, takes it from the first
pinned publisher that offers it, and orders no recipe, so the recipe that
builds the environment package uses an earlier build of it. Unlike a
bootstrap request, it must be present.
[`cps install --build-deps`](../client/system.md#install-a-packages-build-dependencies)
leaves it out.

A worker that builds a whole distribution sets a default once in its
[worker configuration](#sizing-the-build-worker) instead of in every recipe:

```kdl
schema-version 1 kind="build-worker"
worker {
    environment "build/sandbox"
}
```

CPS adds the default to each recipe that names no environment of its own,
then builds, signs, and saves that effective recipe in the bundle's
`build.kdl`, as it does for [option overrides](#setting-build-options).
Review that file when approving the recipe digest. The published recipe
names its environment, so verifying or rebuilding it needs no worker
configuration. `cps recipe fetch-toolchain` reads `--worker-config` or
`CPS_WORKER_CONFIG` to fetch the default's payloads as well.

## Preparing a source cache

Because builds run offline, add one or more `https://` `url` children to each `source` entry, fetch into a content-addressed cache, and build offline:

```sh
cps source fetch --cache source-cache hello.build.kdl
cps build --repo toolchain-cache --trust-root canopa.trust.json \
    --source-cache source-cache --output hello-build --check-reproducible hello.build.kdl
```

CPS tries URLs in order until one matches the pinned `size` and `sha256` and re-verifies cached objects before reuse so multiple recipes can share one cache safely. Pass `--from sources` to `cps source fetch` to mix local patches with upstream downloads, use `cps source import --from sources --cache source-cache` offline, or skip the cache and pass `--sources DIR` directly to `cps build`.

## Preparing a snapshot from Git

To build a pinned snapshot from an upstream Git branch, tag, or commit with a regular recipe, start with a single-package recipe without a `version` node, a template with a placeholder version (`version="0.0.0-0"`), and a `script` that unpacks `$CPS_SOURCES/git.tar`:

```sh
cps source git-snapshot --git https://git.example.org/hello.git --branch main \
    --repo packages --trust-root canopa.trust.json --output snapshot hello.build.kdl
cps source fetch --from snapshot/sources --cache source-cache snapshot/build.kdl
```

Pass `--git` (`https://`, `ssh://`, or local path) plus one of `--branch`, `--tag`, or `--commit <full SHA>`. CPS ignores system and global Git configuration, so filters, line-ending settings, URL rewrites and credential helpers from your own config never apply. It writes a deterministic `snapshot/sources/git.tar`, records the ref and commit as `upstream-version` in `snapshot/manifest.kdl`, and pins both in `snapshot/build.kdl` (submodules need separate `source` pins). Valid version tags (stripping an optional lowercase `v`, like `v1.2.0` → `1.2.0`) become the package version directly; branches, commits, and other tags allocate monotonic `0.0.0-N` versions so numbered releases always sort above snapshots.

## Building and publishing with signed evidence

For protected repositories, sign a provenance attestation on the build worker and verify it on a separate publishing machine:

```sh
cps build --repo toolchain-cache --trust-root canopa.trust.json \
    --sources sources --output hello-build \
    --key builder-private.der hello.build.kdl
cps publish bundle --repo repo --key private.der --builder-key builder-public.der \
    --recipe-sha256 "$reviewed_recipe_sha256" hello-build
```

`--key` signs an attestation from a single sandbox build by default (`identical_runs = 1`), leaving reproducibility to be verified asynchronously via [`cps repo reproducibility`](../publisher/rebuilds.md#reproducibility-registry). Pass `--check-reproducible` alongside `--key` to run two fresh sandboxes with different job counts synchronously (`identical_runs = 2`) and mark the published package reproducible immediately. `--key` accepts `PATH`, `file:PATH`, or `command:DESCRIPTOR` for an [external signer](../publisher/mirrors.md#external-signer-protocol) (`CPS_SIGNER_CONTEXT=attestation`). The bundle contains `build.kdl` (effective recipe), `templates/`, `manifests/NAME.kdl` (expanded manifests), `proto/` (payloads), and `attestation.json`.

The attestation is an [in-toto statement](https://github.com/in-toto/attestation/blob/main/spec/v1/statement.md) in a strict canonical [DSSE envelope](../reference/formats.md#signed-envelopes) (`predicateType` `urn:canopa:cps:published-build-provenance:v1`) covering every produced package, binding recipe and source digests, pinned catalogs and keys, resolved toolchain manifests, omitted bootstrap requests, payload digests, and each published manifest. `cps publish bundle` verifies the attestation, confirms each expanded manifest derives cleanly from its pinned template, and streams payloads into the repository.

> **Tip:** Keep the worker key separate from the repository signing key, and provision the worker public key and reviewed recipe digest independently on the publisher ([publishing policy](../publisher/publishing.md#publishing-policy)).

## Sizing the build worker

CPS imposes no time, memory, CPU, or disk limits on a build. The host sizes the worker, so the same CPS can build a small library and a web browser:

- **Scratch space:** each run's `/build`, `/tmp`, and `/run` live in a work directory under `$TMPDIR`, next to the staged toolchain and outputs. Point `TMPDIR` at a disk for large builds, or at a tmpfs mounted with `size=` to build in RAM with that cap.
- **Time and resources:** run CPS under the limits you want, such as a systemd unit with `RuntimeMaxSec=`, `MemoryMax=`, `TasksMax=`, and `CPUQuota=`, or `timeout`. Every build process lives in the sandbox's PID namespace, which dies with CPS, so killing CPS ends the whole build.

`--worker-config worker.kdl` (or `CPS_WORKER_CONFIG`) holds what is not part of a recipe: an explicit job count (default: available CPUs) and a default [build environment](#the-build-environment), which becomes part of the effective recipe:

```kdl
schema-version 1 kind="build-worker"
worker jobs=8 {
    environment "build/sandbox"
}
```

For example, this builds on disk with a four-hour deadline and 24 GiB of memory:

```sh
TMPDIR=/var/tmp/cps systemd-run --user --wait --pipe --collect \
    -p RuntimeMaxSec=4h -p MemoryMax=24G -p MemorySwapMax=0 -E TMPDIR \
    cps build --worker-config worker.kdl --output hello hello.build.kdl
```
