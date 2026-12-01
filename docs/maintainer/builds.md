# Build a package from pinned sources

[Documentation](../README.md) · [Package maintainers](README.md)

CPS build recipes pin every single input by cryptographic digest so anyone can reproduce your package offline. A recipe locks down the signed toolchain catalog and its trust root, every package manifest template, and every source file.

When you run `cps build`, CPS materializes that exact toolchain inside an offline sandbox, runs your build script, expands your templates into explicit package manifests, and writes a self-contained **bundle** that a publisher can verify and add to a signed catalog.

### Worker prerequisites

Run `cps build` as an unprivileged user on an `x86-64` or `AArch64` Linux machine with:

- Linux 5.11 or newer
- Unprivileged user namespaces and seccomp enabled
- A current Bubblewrap binary at `/usr/bin/bwrap`
- A local CPS repository or synchronized cache containing the signed toolchain catalog

## On this page

- [A first recipe](#a-first-recipe)
- [Recipe structure](#recipe-structure)
  - [The build sandbox](#the-build-sandbox)
- [Collecting installed files](#collecting-installed-files)
  - [Patterns](#patterns)
  - [Collect rule properties](#collect-rule-properties)
  - [Every installed file needs an owner](#every-installed-file-needs-an-owner)
  - [Versions in templates](#versions-in-templates)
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
- [Worker limits](#worker-limits)
- [Tests](#tests)

## A first recipe

A build starts with two files: a **recipe** (`hello.build.kdl`) that pins the toolchain and sources, and a **manifest template** (`hello.kdl`) that describes the package it produces.

### Step 1: Write the recipe and manifest template

Save the build recipe as `hello.build.kdl`:

```kdl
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

Next to it, save the manifest template as `hello.kdl`:

```kdl
schema-version 1 kind="package-manifest"
package "demo/hello" publisher="canopa" summary="Print a greeting" license="MIT" {
    collect "usr/bin/*"
}
```

### Step 2: Fill in the pins

Each digest comes from the file or catalog it pins: `catalog-sha256` is the toolchain repository's signed catalog root (such as the contents of its `current` file), and `key-sha256` is the SHA-256 of the publisher trust root file (from `sha256sum canopa.trust.json`).

For `manifest` and `source` entries, fill in each file's SHA-256 digest (and byte `size` for sources). Template paths resolve relative to the recipe file, source paths resolve relative to `--sources` or your source cache, and the toolchain package (`devel/base` here) supplies the shell, compiler, and utilities through its dependencies.

> **Tip:** You do not need to refresh template, source, or trust-root hashes by hand after initial setup. Let [`cps recipe repin`](orchestration.md#refresh-recipe-pins) update them in place:
> `cps recipe repin --manifests --local-sources --trust-root canopa.trust.json hello.build.kdl`

### Step 3: Build and verify reproducibility

Run the build twice in fresh sandboxes with `--check-reproducible` to confirm identical outputs:

```sh
cps build --repo toolchain-cache --trust-root canopa.trust.json \
    --sources sources --output hello-build --check-reproducible hello.build.kdl
```

## Recipe structure

Every recipe begins with `schema-version 1 kind="build-recipe"` followed by a single `build` node (at most 1 MiB). Set `architecture` to the target architecture and `epoch` (a 32-bit unsigned integer) to fix `SOURCE_DATE_EPOCH` and output timestamps.

| Node | Meaning |
| --- | --- |
| `toolchain solver="sat-v2"` | Required once. Lists at least one `publisher NAME catalog-sha256=... key-sha256=...` pin and at least one `package` request (add `bootstrap=#true` for a [bootstrap request](#bootstrap-requests), and optional `environment NAME` for [the build environment](#the-build-environment)). |
| `manifest PATH sha256=...` | Package template (1 to 64 per recipe). Each template produces one package. |
| `version VERSION upstream-version=...` | Optional shared version for every produced package; omit it if each template declares its own `version`. |
| `source PATH sha256=... size=...` | Pinned input staged under `$CPS_SOURCES`. Add `url` children to [fetch it](#preparing-a-source-cache). |
| `script """..."""` | Required. Runs with `/bin/sh -eu` in `/build`, umask `022`. |
| `discard PATTERN` | Unclaimed installed paths the build may drop. See [collecting](#collecting-installed-files). |
| `strip #false` | Ship ELF objects unstripped (accepts `#true` or `#false`; default `#true`). See [debug information](#stripping-and-debug-information). |
| `option NAME DEFAULT` | Configurable [build option](#setting-build-options). |
| `sandbox { allow ... }` | Selectively lifts default sandbox restrictions. See [the sandbox](#the-build-sandbox). |

A **template** is simply an ordinary package manifest that may omit `version` (when the recipe supplies one) and use `collect` rules. The finished manifests `cps build` writes into the bundle are always completely explicit, with every path, mode, owner, and digest spelled out.

### Build script environment

Your `script` runs against the read-only toolchain root with a fixed, deterministic environment:

| Variable | Value |
| --- | --- |
| `DESTDIR` | `/out`, where the script installs the package files |
| `CPS_SOURCES` | `/sources`, the pinned sources at their recipe paths, read-only |
| `SOURCE_DATE_EPOCH` | The recipe's `epoch` |
| `CPS_BUILD_JOBS`, `MAKEFLAGS` | The worker's [job count](#parallel-jobs), and `-jN` |
| `CPS_BUILD_NAME` | The value of each declared option `NAME` |
| `PATH` | `/usr/bin:/bin` |
| `HOME`, `TMPDIR` | `/build/home` and `/tmp` |
| `USER`, `LOGNAME`, `HOSTNAME` | `builder`, `builder`, and `cps-build` |
| `LC_ALL`, `LANG`, `TZ` | `C`, `C`, and `UTC` |

A toolchain can provide extra default variables in `usr/lib/cps/build-environment` (one literal `NAME=value` per line; blank lines and `#` comments are ignored), without overriding anything listed above or any `CPS_BUILD_*` variable. For example, a toolchain whose coreutils quote `env` output can set `QUOTING_STYLE=literal` there for every build.

### The build sandbox

Inside the sandbox, your script runs as UID/GID `1000` (`builder`) on hostname `cps-build`. Everything else in `/` comes strictly from the pinned toolchain, including `/etc/passwd`, `/etc/group`, and `/etc/hosts` (so if test suites look up the current user or `localhost`, include entries for that identity in the toolchain).

Every build runs inside private namespaces with loopback-only networking, a read-only toolchain and sources, no Linux capabilities, and the worker's [resource limits](#worker-limits). UNIX sockets are always allowed. If a build or test suite needs loopback TCP, `ptrace`, or nested user namespaces, lift only what it needs in a `sandbox` block (which is part of the recipe digest reviewed by publishers and signed in attestations):

```kdl
sandbox {
    allow "socket:inet" "socket:inet6"
    allow "syscall:ptrace"
}
```

| Allowance | Lifts |
| --- | --- |
| `socket:inet`, `socket:inet6` | IPv4 or IPv6 sockets (only loopback is reachable). |
| `socket:netlink-route` | Route netlink sockets, used by `getifaddrs()`. Other netlink protocols stay denied. |
| `syscall:NAME` | Selected restricted syscalls (see list below). |
| `user-namespaces` | Creating nested user namespaces, such as in sandboxing tool test suites. |

<details markdown="1">
<summary>Sandbox mountpoint restrictions and allowed syscall list</summary>

- Toolchain packages cannot ship files inside the sandbox mountpoints (`build`, `dev`, `out`, `proc`, `recipe`, `run`, `sources`, `tmp`).
- `syscall:NAME` accepts `bpf`, `perf_event_open`, `userfaultfd`, `add_key`, `keyctl`, `request_key`, `ptrace`, `process_vm_readv`, `process_vm_writev`, `pidfd_getfd`, `io_uring_setup`, `io_uring_enter`, and `io_uring_register`. When denied, the `io_uring` calls fail with `ENOSYS` and the others with `EPERM`.

</details>

## Collecting installed files

Instead of listing every output file by hand, let upstream install into `$DESTDIR` normally (`make DESTDIR="$DESTDIR" install`) and match the outputs with `collect` patterns in your template.

Here is a realistic recipe for SQLite:

```kdl
schema-version 1 kind="build-recipe"
build architecture="x86_64" epoch=1791504000 {
    toolchain solver="sat-v2" {
        publisher "canopa" catalog-sha256="<catalog SHA-256>" key-sha256="<trust root SHA-256>"
        package "devel/base"
    }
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
    make
    make DESTDIR="$DESTDIR" install
    """
}
```

And its `sqlite.kdl` template:

```kdl
schema-version 1 kind="package-manifest"
package "system/sqlite" publisher="canopa" summary="SQL database engine library" license="blessing" homepage="https://www.sqlite.org/" {
    require "system/elf-runtime"
    collect "usr/lib/libsqlite3.so*"
    collect "usr/include/**"
    collect "usr/lib/pkgconfig/*"
}
```

Every matched regular file or symlink becomes an explicit `file` or `symlink` action. Explicit actions in the template always take precedence over `collect` rules (so you can write `collect "usr/bin/*"` alongside an explicit `file "usr/bin/su" mode="4755"`), and within a template the first matching `collect` rule wins. Directories are never collected automatically; add explicit `dir` actions when a directory needs custom metadata or must exist while empty.

<details markdown="1">
<summary>How collect handles hard links</summary>

- If a collected file shares an inode with an earlier collected file in the same package, it becomes a `hardlink` when its rule gives it the same mode, owner, and variants, either the same facet or an un-faceted first file, and does not set `preserve=#true`. Otherwise it stays an independent `file` with its own rule's metadata.

</details>

### Patterns

Patterns are root-relative paths with no leading `/`:

- `**` matches any number of whole path components, and at least one when at the end of a pattern (so `usr/include/**` matches everything inside `usr/include`, not the directory itself).
- `*` matches any run of characters within one path component.
- `?` matches one character within a component.
- Every other character is literal.

`discard` rules and trigger `watch`/`output` patterns use this exact same syntax.

### Collect rule properties

| Property | Default |
| --- | --- |
| `mode` | `"0755"` when the installed file has an execute bit, otherwise `"0644"` |
| `owner`, `group` | `"root"` |
| `preserve` | `#false` |
| `facet` | The built-in facet below. `facet=#null` ships the paths without a facet. |
| `architecture`, `variant.NAME` | None |

When you leave `facet` off a `collect` rule, CPS assigns the first matching built-in facet automatically:

| Paths | Facet |
| --- | --- |
| `usr/include/**`, `usr/lib/pkgconfig/**`, `usr/share/pkgconfig/**`, `usr/lib/cmake/**`, `usr/share/aclocal/**` | `devel` |
| A symlink matching `usr/lib/*.so` | `devel` |
| `usr/share/man/**` | `doc.man` |
| `usr/share/info/**` | `doc.info` |
| `usr/share/doc/**` | `doc` |
| `usr/lib/debug/**` | `debug.symbols` |
| `usr/share/locale/LANG/**` | `locale.LANG`, lowercased, with characters other than letters, digits, `_`, and `-` replaced by `-`, so `pt_BR` becomes `locale.pt_br` |

### Every installed file needs an owner

Nothing installed into `$DESTDIR` is quietly dropped. Every regular file and symlink must be claimed by exactly one package or matched by a `discard` pattern, or `cps build` fails and lists what was left behind (much like `rpmbuild` catching unpackaged files):

```text
cps: the build installed 1 file(s) that no output claims; add collect or file actions, or a recipe discard pattern:
  usr/lib/liblz.a
```

Claim the path with `collect` or an explicit `file` action, or drop it intentionally with `discard` (which applies only to paths no package claims). A `collect` rule that matches nothing also fails the build so stale templates get caught early, and an explicit `file` action requires an installed regular file at that exact path.

> **Warning:** Files or symlinks installed under `$DESTDIR/var` always fail the build because [packages never ship /var](manifests.md#packages-never-ship-var-declare-it-with-tmpfilesd-and-sysusersd). Ship a `tmpfiles.d` rule to create the path at boot instead, and either stop upstream from writing to `/var` or drop those files with `discard "var/**"`. Empty directories under `$DESTDIR/var` are ignored, and `collect` rules cannot name `var`.

### Versions in templates

Putting a `version` node in the recipe keeps routine upgrades clean: every template omits `version` and `upstream-version`, so bumping to a new upstream release only edits the recipe's `version` and `source` pins without changing your templates' SHA-256 digests. Without a recipe `version` node, each template sets its own `version`.

Inside a template, write `{version}` in any dependency constraint (including `when-version` on `conditional`, and `optional`) to lock sibling packages to the same build, such as `require "library/liblz" version="={version}"`.

## Building several packages from one recipe

CPS has no subpackages. When one upstream build produces outputs that should be installed separately or carry different dependencies (like a shared library and its CLI tools), list multiple `manifest` templates in one recipe. Clients see ordinary, independent packages. Keep optional files that add no dependencies (headers, man pages, debug symbols) inside their package as a [facet](manifests.md#choosing-between-a-facet-a-package-and-a-variant).

### Example: splitting a library and its CLI tools

Recipe (`lz.build.kdl`):

```kdl
schema-version 1 kind="build-recipe"
build architecture="x86_64" epoch=1767225600 {
    toolchain solver="sat-v2" {
        publisher "canopa" catalog-sha256="<catalog SHA-256>" key-sha256="<trust root SHA-256>"
        package "devel/base"
    }
    version "2.4.0-1" upstream-version="2.4.0"
    manifest "liblz.kdl" sha256="<template SHA-256>"
    manifest "lz.kdl" sha256="<template SHA-256>"
    discard "usr/lib/liblz.a"
    source "lz-2.4.0.tar.gz" sha256="<source SHA-256>" size=481920 {
        url "https://lz.example.org/releases/lz-2.4.0.tar.gz"
        url "https://mirror.example.net/lz/lz-2.4.0.tar.gz"
    }
    script """
    tar -xzf "$CPS_SOURCES/lz-2.4.0.tar.gz"
    cd lz-2.4.0
    make PREFIX=/usr
    make PREFIX=/usr DESTDIR="$DESTDIR" install
    """
}
```

Library template (`liblz.kdl`), claiming the shared library, headers, and `pkg-config` metadata:

```kdl
schema-version 1 kind="package-manifest"
package "library/liblz" publisher="canopa" summary="LZ compression library" license="BSD-3-Clause" homepage="https://lz.example.org/" {
    collect "usr/lib/liblz.so*"
    collect "usr/include/**"
    collect "usr/lib/pkgconfig/*"
}
```

Tools template (`lz.kdl`), claiming the binaries and man pages and pinning the library with `{version}`:

```kdl
schema-version 1 kind="package-manifest"
package "apps/lz" publisher="canopa" summary="LZ compression tools" license="BSD-3-Clause OR GPL-2.0-only" homepage="https://lz.example.org/" {
    require "library/liblz" version="={version}"
    collect "usr/bin/*"
    collect "usr/share/man/**"
}
```

### What `cps build` produces

`cps build` prints one line per package and writes both expanded manifests into the bundle. Here is what `library/liblz` looks like once expanded, with its runtime library unconditional, its headers, `.pc` file, and unversioned `.so` link in `devel`, and its split debug symbols in `debug.symbols`:

```kdl
schema-version 1 kind="package-manifest"
package "library/liblz" publisher="canopa" version="2.4.0-1" upstream-version="2.4.0" summary="LZ compression library" license="BSD-3-Clause" homepage="https://lz.example.org/" {
    file "usr/include/lz.h" mode="0644" facet="devel"
    symlink "usr/lib/liblz.so" target="liblz.so.1" facet="devel"
    symlink "usr/lib/liblz.so.1" target="liblz.so.1.0.0"
    file "usr/lib/liblz.so.1.0.0" mode="0755"
    file "usr/lib/pkgconfig/lz.pc" mode="0644" facet="devel"
    file "usr/lib/debug/.build-id/3d/ff3394e4b04b36c16dbd201c952eecdb4e9d3f.debug" mode="0644" facet="debug.symbols"
}
```

At publication time, CPS adds [generated library dependencies](manifests.md#generated-shared-library-dependencies) (`library/liblz` provides `cap/elf/x86_64/liblz.so.1` and `apps/lz` requires it). Preview them anytime with `cps manifest generated --proto bundle/proto bundle/manifests/apps/lz.kdl`.

### Rules for multi-package recipes

Every package in a recipe must share the same publisher and use unique package names. A single sandboxed build runs and partitions `$DESTDIR` across templates, so claiming the same path in two templates fails the build (except for `dir` actions with identical `mode`, `owner`, and `group`). Two packages also cannot ship ELF objects with the same GNU build ID, since split debug info can only belong to one package.

One attestation covers all produced packages, and `cps publish bundle` publishes them together in one signed catalog update. Your publish policy must approve each package with the same recipe digest (see [Publish and retire packages](../publisher/publishing.md#publishing-policy)).

## Stripping and debug information

By default, `cps build` automatically strips native ELF executables, shared objects, relocatable objects, and static archives, keeping their debug info inside the same package under `debug.symbols` (see [debug symbols](manifests.md#example-debug-symbols)).

### Executables and shared objects

Every executable or shared object containing symbols or DWARF sections must carry a GNU build ID (link with `-Wl,--build-id`, or the build fails). After your script finishes, CPS runs the toolchain's `objcopy` inside the sandbox (with no recipe `sandbox` allowances enabled) to extract debug data into `usr/lib/debug/.build-id/xx/yyyy.debug` (`objcopy --only-keep-debug`) and strip the binary in place (`objcopy --strip-unneeded`, keeping the build ID note and section order for reproducibility).

CPS adds a `file` action for the `.debug` file with mode `0644`, the object's owner and variants, and `facet="debug.symbols"`. Because `debug.*` facets start off, debuggers find these files automatically by build ID once an image enables them (`facet "debug.symbols" #true` or `facet set apps/lz:debug.symbols=true`).

### Relocatable objects and static archives

Relocatable objects (including uncompressed kernel modules) and static archives need to keep their symbol tables and relocations for linking. When they contain debug sections, CPS strips them with `objcopy --strip-debug` (keeping linker data plus `.gnu.lto_*` and `.gnu.debuglto_*` LTO sections) and stores a compressed debug delta at `usr/lib/debug/ORIGINAL_PATH.cps-debug` with `facet="debug.symbols"` (for example, `usr/lib/debug/usr/lib/libexample.a.cps-debug`). No build ID is needed, archive metadata is normalized for reproducibility, and objects without debug sections stay untouched.

To link against a static library with full debug symbols, enable `debug.symbols` and restore the unstripped archive first:

```sh
cps debug restore /usr/lib/libexample.a \
    --symbols /usr/lib/debug/usr/lib/libexample.a.cps-debug \
    --output ./libexample-debug.a
cc -g main.c ./libexample-debug.a -o example
```

<details markdown="1">
<summary>How cps debug restore works</summary>

- Unchanged code and LTO sections are referenced from the normal stripped file rather than duplicated in the `.cps-debug` delta.
- `cps debug restore` needs no external tools: it verifies the delta matches the exact stripped file, checks the restored file's SHA-256 before writing to a new output path, and reproduces the complete unstripped ELF or archive layout (including debug relocations, archive indexes, member order, and repeated member names).
- Enabling `debug.symbols` leaves normal linker paths unchanged; `.cps-debug` files are restoration inputs, not linker inputs.

</details>

### What stripping skips and how to disable it

To ship all objects unstripped as installed, add `strip #false` inside `build`. Otherwise, the toolchain must supply `objcopy` whenever any shipped object needs stripping.

> **Note:** Debug splitting happens at build time. Previously published packages with unsplit debug info need a revision bump and rebuild; changing facets on an image never rewrites existing payloads.

<details markdown="1">
<summary>Files automatically skipped by stripping</summary>

- Scripts, EFI images, objects for another architecture, compressed kernel modules, thin archives, and archives containing foreign or non-ELF members (such as LLVM bitcode).
- Signed kernel modules (files ending in `~Module signature appended~`), which stay byte-for-byte untouched so module signatures remain valid. Strip kernel modules before signing them if you want them shipped without debug info.

</details>

## Parallel jobs

CPS passes the worker's job count into the sandbox as `CPS_BUILD_JOBS` and `MAKEFLAGS=-jN`, so plain `make` runs in parallel automatically. For other build systems, pass `$CPS_BUILD_JOBS` explicitly, such as `ninja -j "$CPS_BUILD_JOBS"` or `cargo build --jobs "$CPS_BUILD_JOBS"`.

The count comes from `jobs` in [worker configuration](#worker-limits), or otherwise the CPUs available to CPS capped by any cgroup CPU quota.

> **Note:** Job count is a worker property, not a recipe input, and is never recorded in attestations. Build outputs must not depend on it: `--check-reproducible` intentionally runs the second build with a different job count and fails if any output file or expanded manifest differs. The build option name `JOBS` is reserved.

## Setting build options

If a recipe needs configurable knobs like compiler flags or feature toggles, declare each option with its default inside `build`:

```kdl
option "CFLAGS" "-O2"
script """
make "CFLAGS=$CPS_BUILD_CFLAGS"
make "CFLAGS=$CPS_BUILD_CFLAGS" DESTDIR="$DESTDIR" install
"""
```

An option named `NAME` is exported as `CPS_BUILD_NAME`. Override defaults at build time with `--option NAME=VALUE`:

```sh
cps build --toolchain-config toolchain.kdl --source-cache source-cache \
    --output custom --check-reproducible --option 'CFLAGS=-O3 -g' hello.build.kdl
```

Both reproducibility runs use the same effective option values. CPS writes the effective recipe to `custom/build.kdl`, and builder attestations sign that effective recipe's digest. Changing an option produces a different recipe digest than the original, so review the effective recipe before approving its digest for publication and reuse the archived values for exact rebuilds.

<details markdown="1">
<summary>Option naming and size limits</summary>

- Names can be up to 64 characters, must start with an uppercase ASCII letter, and may contain only uppercase ASCII letters, digits, and underscores.
- Values can be up to 16 KiB.

</details>

## Debugging a recipe in its build environment

When a build fails, or while iterating on a new recipe, drop into an interactive shell or run a single command inside the exact build sandbox:

```sh
cps develop --toolchain-config toolchain.kdl --source-cache source-cache \
    --workspace . hello.build.kdl
cps develop --toolchain-config toolchain.kdl --source-cache source-cache \
    --workspace . hello.build.kdl -- make check
```

`cps develop` gives you the exact verified toolchain, pinned sources, build options, and offline sandbox from the recipe. You start in fresh writable scratch space by default, or pass `--workspace DIR` to bind-mount `DIR` read-write at `/build/workspace` and start there. The recipe's script is at `/recipe/build.sh` if you want to run it directly, anything written to `$DESTDIR` is temporary, and commands inherit your standard streams (passing through `TERM`, blocking `TIOCSTI`/`TIOCLINUX` with seccomp on a TTY) and return their exit status.

## Building with several publishers

When your compiler and base dependencies live in separate signed catalogs, pin each publisher in the `toolchain` block using its catalog digest and the SHA-256 of its trust root file (such as `sha256sum tools.trust.json`):

```kdl
toolchain solver="sat-v2" {
    publisher "canopa" catalog-sha256="<catalog SHA-256>" key-sha256="<trust root SHA-256>"
    publisher "tools" catalog-sha256="<catalog SHA-256>" key-sha256="<trust root SHA-256>"
    package "devel/base"
    package "cps://tools/devel/compiler@1.0.0-0"
}
```

Unqualified `package` requests resolve from the first pinned publisher that offers that name; publisher-qualified requests select a specific pinned publisher.

### Configure the worker's `toolchain.kdl`

Give the worker a `toolchain-config` file mapping those publishers to local repositories and trust-root files (relative paths resolve against the config file):

```kdl
schema-version 1 kind="toolchain-config"
publisher "canopa" {
    repository "cache/canopa"
    trust-root "keys/canopa.trust.json"
}
publisher "tools" {
    repository "cache/tools"
    trust-root "keys/tools.trust.json"
}
```

```sh
cps build --toolchain-config toolchain.kdl --source-cache source-cache \
    --output bundle --check-reproducible --key builder.der example.build.kdl
```

> **Warning:** `toolchain.kdl` must list the exact set of publishers pinned by the recipe. CPS rejects a `toolchain-config` containing extra publishers the recipe does not pin, so a shared `CPS_TOOLCHAIN_CONFIG` only matches recipes that pin that exact set.

### Environment defaults for busy workers

Workers building many recipes can export defaults once instead of passing the same flags every time:

```sh
export CPS_TOOLCHAIN_CONFIG=$PWD/toolchain.kdl CPS_SOURCE_CACHE=$PWD/source-cache
cps build -o bundle --check-reproducible --key builder.der example.build.kdl
```

When the matching flag is omitted, `cps build` and `cps develop` read `CPS_TOOLCHAIN_CONFIG` (`--toolchain-config`), `CPS_SOURCE_CACHE` (`--source-cache`), and `CPS_WORKER_CONFIG` (`--worker-config`). Explicit `--repo` with `--trust-root`, or `--sources`, overrides the environment variable it replaces. CPS never auto-loads config files from the current directory, so every input stays explicit.

> **Warning:** `cps recipe fetch-toolchain` requires `--toolchain-config` explicitly and ignores `CPS_TOOLCHAIN_CONFIG`.

CPS checks every trust root against its `key-sha256` pin, reads the exact signed catalog from its local repository, and records the ordered pins and selected package manifests in the build evidence. When a toolchain catalog moves forward, update your recipes with [`cps recipe repin --toolchain-catalog`](orchestration.md#refresh-recipe-pins).

## Bootstrap requests

Core packages sometimes form build cycles (a C library needing a compiler that links it, or a login library and service manager linking each other). Break cycles by building one side against an earlier build of the other using `bootstrap=#true`:

```kdl
toolchain solver="sat-v2" {
    publisher "canopa" catalog-sha256="<catalog SHA-256>" key-sha256="<trust root SHA-256>"
    package "devel/base"
    package "library/systemd" bootstrap=#true
}
```

A bootstrap request differs from an ordinary toolchain request in two ways: [`cps recipe order`](orchestration.md#order-recipe-builds) does not order this recipe after the recipe that builds `library/systemd`, and if no pinned catalog offers the package yet, CPS simply omits it instead of failing the build. Your build script should handle both cases (for example, with a Meson `auto` feature or configure-time detection).

Otherwise, a bootstrap request resolves like any unqualified request from the first pinned publisher that has it, along with its dependencies (it cannot name a specific publisher; publisher pin order picks between a bootstrap-stage package and an earlier distro build). Any omitted bootstrap requests are recorded in the [build evidence](#building-and-publishing-with-signed-evidence), checked during attestation verification, and re-verified when a publisher sets [`verify-toolchains=#true`](../publisher/publishing.md#publishing-policy).

## The build environment

A toolchain root needs more than tools to run a build script: account files,
a hosts file, or [environment defaults](#recipe-structure). Those files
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
[worker configuration](#worker-limits) instead of in every recipe:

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

Because builds run offline, populate a content-addressed source cache before running `cps build`. Add one or more `url` children to each `source` entry in your recipe:

```kdl
source "hello.c" sha256="<source SHA-256>" size=1234 {
    url "https://upstream.example.org/releases/hello.c"
    url "https://mirror.example.net/hello/hello.c"
}
```

Fetch the sources into the cache, then build offline:

```sh
cps source fetch --cache source-cache hello.build.kdl
cps build --repo toolchain-cache --trust-root canopa.trust.json \
    --source-cache source-cache --output hello-build --check-reproducible hello.build.kdl
```

To mix checked-in local patches with upstream downloads, run `cps source fetch --from sources --cache source-cache hello.build.kdl` (CPS checks `--from` first and stops if a local file fails digest verification). You can also populate a cache completely offline with `cps source import --from sources --cache source-cache hello.build.kdl`, refresh pins when sources change with `cps recipe repin --sources sources` or `--local-sources` (CPS's equivalent of `updpkgsums`), or skip the cache and pass `--sources DIR` directly to `cps build` (which still verifies every input offline before staging it under `$CPS_SOURCES`).

<details markdown="1">
<summary>HTTPS download and cache rules</summary>

- URLs must use `https://` without credentials or fragments.
- CPS tries URLs in order and accepts the first that delivers the exact `size` and `sha256`, following up to 10 HTTPS-only redirects with a 30-minute per-download timeout.
- Cached objects are re-verified before reuse, and multiple recipes can share one cache safely by digest.

</details>

## Preparing a snapshot from Git

To build a pinned snapshot from an upstream Git branch, tag, or commit using a regular recipe, use `cps source git-snapshot`. Start with a single-package recipe that has no `version` node (CPS chooses the version) and a manifest template with a placeholder such as `version="0.0.0-0"` (which may still use `collect` rules), and have the `script` unpack `$CPS_SOURCES/git.tar`:

```sh
cps source git-snapshot --git https://git.example.org/hello.git --branch main \
    --repo packages --trust-root canopa.trust.json --output snapshot hello.build.kdl
cps source fetch --from snapshot/sources --cache source-cache snapshot/build.kdl
```

### Selecting the ref and what CPS generates

Pass `--git` with an `https://`, `ssh://`, or local (`file`) repository path, plus exactly one of `--branch main`, `--tag v1.2.0`, or `--commit <full SHA-1 or SHA-256>` (the remote must allow fetching the resolved commit by SHA; lightweight and annotated tags both resolve to their commit).

CPS writes a deterministic archive to `snapshot/sources/git.tar`, records `branch@commit`, `tag:NAME@commit`, or the full commit ID as `upstream-version` in `snapshot/manifest.kdl`, and pins both the manifest and archive by SHA-256 in `snapshot/build.kdl` (Git submodules need separate `source` pins). Feed `snapshot/build.kdl` and your source cache straight into `cps build` and `cps publish bundle`.

### How snapshot versions are chosen

If a tag looks like a valid CPS version after stripping an optional lowercase `v`, CPS uses it directly (`v1.2.0` becomes `1.2.0`; `1.3.0-rc.1` keeps its spelling) while still recording the tag and commit in `upstream-version`.

For branches, commit SHAs, and other tags, CPS allocates monotonically increasing versions in the `0.0.0-N` series, tracked independently of numbered releases (including published and withdrawn snapshots) so releases like `1.2.0` always sort above snapshots. Concurrent snapshot preparations for the same package serialize cleanly, and repeating the latest preparation with identical inputs reuses its version while it is still eligible.

## Building and publishing with signed evidence

For protected repositories, let the build worker sign a provenance attestation after proving reproducibility, and have a separate publishing machine verify that evidence before admitting the bundle:

```sh
cps build --repo toolchain-cache --trust-root canopa.trust.json \
    --sources sources --output hello-build --check-reproducible \
    --key builder-private.der hello.build.kdl
cps publish bundle --repo repo --key private.der --builder-key builder-public.der \
    --recipe-sha256 "$reviewed_recipe_sha256" hello-build
```

### Reproducibility and signing keys

`cps build` resolves the toolchain from pinned catalogs, verifies every payload, mounts toolchain and sources read-only, fixes user, hostname, locale, timezone, umask, paths, and [`SOURCE_DATE_EPOCH`](https://reproducible-builds.org/docs/source-date-epoch/), isolates namespaces with [Bubblewrap](https://github.com/containers/bubblewrap/blob/main/README.md), and enforces the recipe's [sandbox restrictions](#the-build-sandbox) via seccomp.

`--check-reproducible` runs a second build in a fresh sandbox with a different job count (on the same worker kernel and CPU) and refuses to emit the bundle unless every file hash and expanded manifest matches identically. Passing `--key` requires `--check-reproducible`, and `--key` accepts `PATH`, `file:PATH`, or `command:DESCRIPTOR` so keys can stay inside a hardware token or KMS behind an [external signer](../publisher/mirrors.md#external-signer-protocol) (receiving `CPS_SIGNER_CONTEXT=attestation`).

### Bundle layout

| Path | Contents |
| --- | --- |
| `build.kdl` | The effective recipe, including option overrides |
| `templates/` | The pinned templates at their recipe paths |
| `manifests/NAME.kdl` | Each package's expanded manifest, such as `manifests/apps/lz.kdl` |
| `proto/` | The packaged regular-file payloads |
| `attestation.json` | The signed build statement, when built with `--key` |

The expanded manifests carry every packaged mode, owner, directory entry, and symlink.

### Attestation format and verification

After both reproducibility runs match, the worker key signs a single [in-toto statement](https://github.com/in-toto/attestation/blob/main/spec/v1/statement.md) in a [DSSE envelope](https://github.com/secure-systems-lab/dsse/blob/master/protocol.md) (`predicateType` `urn:canopa:cps:published-build-provenance:v1`). One statement covers every package the build produced, binding recipe and source digests, pinned publisher catalogs and keys, resolved toolchain manifests, any absent [bootstrap requests](#bootstrap-requests), every payload's hash and size, and each package's exact published KDL manifest (including generated library dependencies) as subject `manifest/NAME`. Because the whole build is the unit of trust, packages can never be mixed across runs; each catalog entry references that attestation, and clients verify each package against its own manifest and payloads inside it.

During publication, `cps publish bundle` verifies the attestation, confirms each expanded manifest validly derives from its pinned template (same metadata, dependencies, and explicit actions, followed only by valid collected and debug actions), and streams the attested payloads into the repository.

> **Tip:** Provision the worker public key and expected recipe digest on the publishing machine from independently reviewed inputs, and keep the publishing signing key separate from the build worker key. For protected repositories, hand the publisher the bundle and everything needed to [review its recipe and worker evidence](../publisher/publishing.md#publishing-policy).

<details markdown="1">
<summary>Strict DSSE envelope encoding rules</summary>

Just like a [signed catalog envelope](../publisher/publishing.md#signed-catalog-format), CPS accepts only one canonical byte representation:

- Compact JSON with keys `payloadType`, `payload`, `signatures` in that exact order.
- `payloadType` equal to `application/vnd.in-toto+json`, with padded standard base64 for `payload` and signatures.
- 1 to 16 signatures sorted by unique `keyid` (lowercase SHA-256 of the raw Ed25519 public key) with 64-byte signatures.
- Any other spelling or undecodable signature is rejected. Signatures from trusted keys must verify; signatures from untrusted keys (such as witnesses an image does not trust) are skipped.

</details>

## Worker limits

Keep runaway builds bounded with `--worker-config worker.kdl` (worker limits stay separate from recipes; the same file can also name a default [build environment](#the-build-environment), which becomes part of the effective recipe). Every sandbox enforces a wall-clock deadline, bounded scratch mounts, per-file and total output caps, and a log cap. Here are the built-in defaults, plus an explicit `jobs=8` (which otherwise defaults to available CPUs):

```kdl
schema-version 1 kind="build-worker"
worker timeout-seconds=3600 scratch-bytes=8589934592 file-bytes=8589934592 output-bytes=17179869184 log-bytes=16777216 jobs=8
```

<details markdown="1">
<summary>Worker limit ranges and mount bounds</summary>

- `jobs`: `1` to `1024`.
- `timeout-seconds`: `1` to `604800` (on expiry, CPS kills the sandbox and all descendants without publishing the bundle).
- `scratch-bytes`: at least `4096`; applies separately to `/build` and `/tmp`, while `/run` has a fixed 64 MiB cap.
- Pair CPS with a worker-provided disk quota to bound aggregate disk usage on the writable output filesystem.

</details>

### Adding cgroup v2 CPU, memory, and task limits

To enforce CPU, memory, and task limits, point `worker.kdl` at a delegated cgroup v2 directory. All three properties (`cpu-percent` `1..=100000`, `memory-bytes` ≥ `1`, `tasks` ≥ `1`) must be set together:

```kdl
schema-version 1 kind="build-worker"
worker timeout-seconds=3600 {
    cgroup "/sys/fs/cgroup/path/to/cps-worker.service" cpu-percent=200 memory-bytes=8589934592 tasks=256
}
```

When running under a systemd worker service, delegate `cpu memory pids`, place CPS in a leaf subgroup (such as `DelegateSubgroup=supervisor`), and enable all three controllers in the delegated parent's `cgroup.subtree_control` before building. For each sandbox run, CPS creates a fresh child cgroup, applies the limits with swap disabled before starting, and cleans up the child cgroup on success, timeout, or OOM. If configured limits cannot be applied, the build refuses to start. See [systemd cgroup delegation](https://systemd.io/CGROUP_DELEGATION/) and [Linux cgroup v2](https://docs.kernel.org/admin-guide/cgroup-v2.html).

## Tests

Verify your worker setup and build workflows with the end-to-end test scripts:

- [`tests/build.sh`](../../tests/build.sh): Requires Bubblewrap, Bash, a C compiler with static libc, binutils, Python 3, and OpenSSL. Exercises isolation, reproducibility, signed provenance, and package installation.
- [`tests/build-outputs.sh`](../../tests/build-outputs.sh): Uses the same tools to build two packages from one recipe with `collect` rules, `discard` patterns, split debug info, and worker job counts, then publishes, installs, and verifies a rebuild.
- [`tests/systemd-build-worker.sh`](../../tests/systemd-build-worker.sh): Checks cgroup resource enforcement and cleanup inside a temporary delegated user scope.
- [`tests/sources.sh`](../../tests/sources.sh): Spins up a local TLS server to test HTTPS source downloads and cache integrity.
