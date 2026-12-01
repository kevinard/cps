# Write a package manifest

[Documentation](../README.md) · [Package maintainers](README.md)

A **package manifest** describes one version of one package: its metadata, its dependencies, and every file, systemd action, or trigger it installs. Because CPS never runs install scripts, the manifest is the complete, auditable record of what a package changes on disk.

You can write a manifest by hand, generate a draft from a staged prototype directory, or let a [build recipe](builds.md) expand it automatically from file patterns. Once you have one, test it in a disposable [inactive image](../client/images.md).

## On this page

- [Manifest structure](#manifest-structure)
- [Package metadata](#package-metadata)
- [Versions](#versions)
- [Dependencies](#dependencies)
  - [Version constraints](#version-constraints)
  - [Alternatives and conditions](#alternatives-and-conditions)
  - [Virtual packages](#virtual-packages)
  - [Recommended packages](#recommended-packages)
- [Generating a manifest from a prototype](#generating-a-manifest-from-a-prototype)
- [Generated shared-library dependencies](#generated-shared-library-dependencies)
  - [Reviewing runtime dependencies](#reviewing-runtime-dependencies)
- [Filesystem actions](#filesystem-actions)
  - [Packages never ship /var; declare it with tmpfiles.d and sysusers.d](#packages-never-ship-var-declare-it-with-tmpfilesd-and-sysusersd)
  - [Owners and groups](#owners-and-groups)
  - [Filesystem permissions](#filesystem-permissions)
  - [Linux file capabilities](#linux-file-capabilities)
- [Facets and variants](#facets-and-variants)
  - [Choosing between a facet, a package, and a variant](#choosing-between-a-facet-a-package-and-a-variant)
  - [Example: debug symbols](#example-debug-symbols)
- [Mediated links](#mediated-links)
- [Change the file layout between versions](#change-the-file-layout-between-versions)
- [Move preserved configuration](#move-preserved-configuration)
- [Require a trial boot](#require-a-trial-boot)

## Manifest structure

Every manifest is a KDL 2 document starting with `schema-version 1 kind="package-manifest"` and a single `package` node. Properties on `package` carry metadata; child nodes declare dependencies, filesystem actions, [systemd and kernel actions](systemd.md), and [triggers](triggers.md).

Here is a complete manifest for a small text editor:

```kdl
schema-version 1 kind="package-manifest"
package "apps/editor" publisher="canopa" version="2.1.0-1" upstream-version="2.1" summary="A lightweight text editor" license="MIT OR Apache-2.0" homepage="https://editor.example.org/" source-url="https://editor.example.org/releases/editor-2.1.tar.gz" {
    require "library/libdisplay" version=">=1.4.0-0, <2.0.0-0"
    recommends "apps/editor-help" version=">=2.1.0-0"
    optional "apps/editor-spellcheck" version=">=2.0.0-0" description="Check spelling while typing"
    dir "usr/share/editor" mode="0755"
    file "usr/bin/editor" mode="0755"
    symlink "usr/bin/edit" target="editor"
    file "usr/share/editor/themes.conf" mode="0644"
    file "etc/editor.conf" mode="0644" preserve=#true
    file "usr/share/man/man1/editor.1" mode="0644" facet="doc.man"
}
```

### Package node properties

| Property | Meaning |
| --- | --- |
| `package NAME` | Package name, such as `apps/editor`. |
| `publisher` | Publisher whose catalog will carry the package. Required. |
| `version` | Package [version](#versions). Required unless supplied by a build recipe. |
| `upstream-version` | Free-form upstream label shown by `cps info`. |
| `architecture` | Restricts the whole package to one architecture, such as `x86_64`. |
| `summary`, `license`, `homepage`, `source-url` | [Descriptive metadata](#package-metadata). |
| `requires-reboot` | `#true` to [require a trial boot](#require-a-trial-boot). |

<details markdown="1">
<summary>Package naming and property limits</summary>

- `package NAME` consists of slash-separated components of lowercase ASCII letters, digits, `.`, `_`, and `-`, each starting with a letter or digit.
- `upstream-version` is at most 256 bytes.

</details>

### Targeting architectures

Set `architecture` on the `package` node (or pass `--arch` to `manifest generate`) when the whole package targets one architecture. Only packages matching an image's architecture participate in dependency resolution and publisher ordering, and source builds must declare the same target architecture.

Leave `architecture` off for portable packages, or for multi-architecture manifests that tag individual actions with `architecture`.

> **Note:** Package IDs are unique within a repository. To publish the same package name and version for two architectures, publish them to separate repositories.

### What publication adds automatically

Never write `sha256` or `size` by hand. During publication, CPS hashes each file straight from the prototype tree, serializes the manifest into [canonical KDL 2.0 form](../reference/formats.md#canonical-manifest-text) (ordering children as dependencies, `provides`, `optional`, `mediate`, filesystem actions, systemd actions, `trigger`, `kernel-install`), and signs the SHA-256 of those canonical bytes.

## Package metadata

Include descriptive metadata so users and auditors know what a package is, how it is licensed, and where upstream lives:

| Property | Purpose |
| --- | --- |
| `summary` | One-line description of the package. |
| `license` | An [SPDX license expression](https://spdx.github.io/spdx-spec/v2.3/SPDX-license-expressions/), such as `GPL-2.0-or-later WITH Linux-syscall-note` or `(MIT OR Apache-2.0) AND BSD-3-Clause`. |
| `homepage` | Upstream project's `https://` or `http://` URL. |
| `source-url` | Upstream release's `https://` or `http://` URL. A [build recipe](builds.md) still pins every source by digest. |

To suggest advisory add-ons that CPS never installs automatically, add `optional` child nodes with a `description` (and an optional version constraint).

> **Note:** Metadata is immutable once published. The signed catalog binds each package's `summary` and manifest digest, which covers every other field. To change metadata on a published package, bump the revision and publish a new version. Run `cps info --manifest NAME` to inspect the full published manifest.

<details markdown="1">
<summary>Metadata validation rules and limits</summary>

- `summary`: one line, at most 256 UTF-8 bytes.
- `license`: at most 1024 bytes. CPS validates SPDX grammar (identifiers with optional `+`, `LicenseRef-`, `AdditionRef-`, and `DocumentRef-` references, uppercase `AND`, `OR`, and `WITH`, and parentheses) without checking identifiers against the SPDX license list, so new identifiers work immediately.
- `homepage` and `source-url`: at most 2048 bytes, `https://` or `http://`, no credentials, written in normalized form (for example, `https://www.sqlite.org/` with its trailing slash).
- `optional`: `description` is at most 1024 bytes. Like other dependency nodes, `optional` rejects `facet` and `variant` selectors.

</details>

## Versions

CPS versions look like `[EPOCH:]RELEASE[-REVISION]`, so common distribution versions such as `1:1.3.2-4`, `262.1-1`, `7.2.14.arch1-1`, and `2.44+r50+g1848099f063e-1` work as written. Use `EPOCH` only if upstream switches to a versioning scheme that sorts backwards, and use `REVISION` for your own packaging bumps.

> **Warning:** A trailing `-` followed by digits is always parsed as the packaging `REVISION`. If an upstream release ends that way (like ImageMagick's `7.1.1-15`), add an explicit revision: `7.1.1-15-0`.

<details markdown="1">
<summary>Version syntax limits</summary>

- Maximum length: 256 bytes.
- `EPOCH`: optional unsigned integer, defaulting to `0`.
- `RELEASE`: starts with a digit and contains ASCII letters and digits joined by single `.`, `+`, `_`, `~`, or `-` separators.
- `REVISION`: optional final `-` followed by a number or dotted numbers, defaulting to `0`.

</details>

### Version ordering

CPS compares versions the same way `dpkg` does: `EPOCH` first, then `RELEASE`, then `REVISION`. Inside each part, digit runs compare numerically (ignoring leading zeros), letters compare in ASCII order (uppercase first), and pre-release markers (`~` and `-` before a letter) sort before the final release.

In practice, that puts common versions in the order you expect:
`1.0~rc1` < `1.0-rc1` < `1.0` < `1.0b3` < `1.0+b1` < `1.0-15-0` < `1.0.1` < `1.0_1`.
Likewise, `rc10` follows `rc2`, `1.0` precedes `1.0.0`, and `7.1.1-15-0` follows `7.1.1-1`.

<details markdown="1">
<summary>Complete tie-breaking table at the first difference</summary>

| Order | At the first difference | Example |
| --- | --- | --- |
| 1 | `~` | `1.0~rc1` precedes `1.0` |
| 2 | `-` before a letter, a pre-release | `1.0-rc1` precedes `1.0` |
| 3 | The end of the part | `1.0` |
| 4 | A digit run | `1.0.5` precedes `1.0.a` |
| 5 | A letter | `1.0b3` follows `1.0` |
| 6 | `+` | `1.0+b1` follows `1.0b3` |
| 7 | `-` before a digit | `1.0-15-0` follows `1.0+b1` |
| 8 | `.` | `1.0.1` follows `1.0-15-0` |
| 9 | `_` | `1.0_1` follows `1.0.1` |

</details>

### Version meaning vs. version spelling

`2.0.0`, `2.0.0-0`, and `0:02.0.0` have the same **meaning** (the same release), so version constraints, `@VERSION` selectors, upgrades, downgrade checks, obsoletion cutoffs, and Git-allocated revisions treat them as equal.

Exact identity, however, uses **spelling**: package IDs, freezes, and signed compositions name one exact string. That makes `2.0.0` and `2.0.0-0` distinct packages (`@2.0.0` matches either, preferring the exact spelling `2.0.0`), and a plan will not swap an installed package for a differently spelled version of the same release unless `@VERSION` or a freeze asks for that spelling (if the installed package cannot stay, the plan holds back or fails instead).

> **Tip:** Pick one spelling convention for your repository, such as always writing `-0`, and stick to it.

## Dependencies

Declare dependencies as child nodes inside `package`:

| Node | Effect |
| --- | --- |
| `require NAME` | The package must be installed. |
| `require-capability CAP` | A package that [provides](#virtual-packages) the capability must be installed. |
| `require-any { package NAME ... }` | One of two or more [alternatives](#alternatives-and-conditions) must be installed. |
| `conditional NAME when=OTHER` | NAME is required whenever the resulting image contains OTHER. |
| `incorporate NAME version=...` | If NAME is installed, its version must match. Does not install NAME. Requires `version`. |
| `exclude NAME` | NAME cannot be installed in matching versions, or at all if `version` is omitted. |
| `recommends NAME` | NAME is [installed when possible](#recommended-packages) and can be removed. |
| `optional NAME description=...` | Advisory add-on that CPS never installs automatically. |

> **Note:** Dependencies cannot carry `facet` or `variant` selectors, because facets and variants filter files inside packages the solver has already chosen. If optional content brings its own dependencies, ship it as a [separate package](#choosing-between-a-facet-a-package-and-a-variant).

### How dependency resolution works

CPS resolves dependencies deterministically with [Resolvo](https://github.com/prefix-dev/resolvo), a SAT solver with a fixed step budget so every machine computes the same plan and gets clear reports when requirements clash. See [IPS dependency types](https://docs.oracle.com/cd/E53394_01/html/E54820/dependtypes.html) for the design lineage.

<details markdown="1">
<summary>File-conflict re-solving and saved plans</summary>

- If two selected packages have colliding file actions, CPS excludes the conflicting version or pair and re-solves.
- When [per-package facet rules](../client/configuration.md#per-package-facet-rules) inherited with dependencies determine whether colliding actions apply, CPS excludes the pair only together with the selected packages that propagate those rules (or could pull in another package that does), keeping alternative solutions open.
- Saved plans record each publisher's selected catalog and whether recommendations are enabled, and `apply` checks the selection against them.

</details>

### Version constraints

A `version` property holds one or more comma-separated clauses that must all match. Each clause starts with `>=`, `<=`, `>`, `<`, or `=` followed by a version (spaces after the operator are fine; omit `version` to allow any version):

```kdl
require "library/libdisplay" version=">=1.4.0-0, <2.0.0-0"
require "library/libfont" version="= 3.2.1-2"
exclude "library/libdisplay" version="<1.2.0-0"
```

Clauses compare by version meaning, so `2.0.0` satisfies `>=2.0.0-0` and `=2.0.0-0`, while `2.0.0-0` does not satisfy `<2.0.0` (and `=1.0` does not match `1.0.0`, which is a different release). Bare versions without an operator, `==`, and `!=` are rejected. Because pre-releases sort lower than final releases, `>=2.0.0-0` excludes `2.0.0-rc1` and `2.0.0~rc1`; name the earliest pre-release explicitly (such as `>=2.0.0~rc1`) if you want to allow them.

### Alternatives and conditions

Use `require-any` when any of several interchangeable packages will do, and `conditional` when a package is only needed if another package is present:

```kdl
require-any {
    package "library/spell-hunspell" version=">=1.7.0-0"
    package "library/spell-aspell"
}
conditional "desktop/editor-plugin" version="=2.1.0-1" when="runtime/desktop" when-version=">=46.0-0"
```

Each `package` child inside `require-any` takes the same `version` constraints as `require`. The solver keeps a compatible alternative that is already installed and retained, and otherwise tries alternatives in written order, so list your preferred default first. Offline removal checks that at least one compatible alternative stays installed.

`conditional` pulls in the target package whenever the resulting image contains a matching `when` package (omit `when-version` to match any version), without ever installing the `when` package itself.

### Virtual packages

When several packages can fill an abstract role (like a mail transport agent), let providers declare a capability with `provides` and consumers depend on it with `require-capability`:

```kdl
provides "cap/mail-transport" version="2.0.0-0"
require-capability "cap/mail-transport" version=">=2.0.0-0"
```

Capability names start with `cap/` and follow package-name rules (`cap/elf/` is reserved for [generated shared-library dependencies](#generated-shared-library-dependencies)). The version on `provides` versions the capability itself independently of the package version: a versioned `require-capability` requires a matching versioned provider, while omitting `version` accepts any versioned or unversioned provider.

<details markdown="1">
<summary>Provider selection and coexistence rules</summary>

- Capabilities have no declared preference order. CPS prefers providers already requested or retained in the transaction, then compatible installed providers, then ascending provider package name.
- Multiple providers can coexist when their files and constraints allow it; removing one requires another compatible provider while any consumer remains.
- Plans, profiles, and installed state record the concrete provider. Users can pick a specific provider by installing it by name, and coexisting providers can share a default command through a [mediator](#mediated-links).

</details>

### Recommended packages

Use `recommends` for helpful companions (like help files or plugins) that users should get by default but remain free to remove:

```kdl
recommends "desktop/editor-help" version=">=2.0.0-0"
```

CPS resolves all required packages first, then adds recommendations on a best-effort basis without changing any already-selected versions. Unavailable or conflicting recommendations are quietly skipped, and recommended packages are marked automatic (unless explicitly requested) so users can remove them without removing the package that recommended them.

Opt-outs stick across upgrades: a skipped or removed recommendation stays out until its declaration changes or another package requires it, while newly added recommendations in a newer version are tried on upgrade.

<details markdown="1">
<summary>Conflict priority, autoremove, and client controls</summary>

- If two recommendations conflict with each other, the one declared first wins and CPS still tries the remaining ones.
- Offline `autoremove` keeps a compatible recommendation as long as the recommending package stays installed.
- `cps install`, `cps upgrade`, and other change commands accept `--no-recommends` (recorded in saved plans). Signed profiles follow their published composition (which may include recommendations selected at publication), and the build toolchain solver considers recommendations too.

</details>

## Generating a manifest from a prototype

If you are packaging by hand instead of using a build recipe's [collect rules](builds.md#collecting-installed-files), install your software into a staging directory (for instance with `DESTDIR`), generate a starting manifest, fill in metadata and dependencies, and publish:

```sh
cps manifest generate --proto proto --publisher canopa --version 1.0.0-0 demo/tool > tool.kdl
cps publish manifests --repo repo --proto proto --key private.der tool.kdl
```

After generating the draft, add your package metadata, dependencies, facets, `preserve=#true` flags, and systemd declarations before publishing. See [IPS prototype manifest generation](https://docs.oracle.com/cd/E88353_01/html/E37839/pkgsend-1.html) for background.

<details markdown="1">
<summary>What cps manifest generate emits and rejects</summary>

- Emits `file`, `dir`, `symlink`, and `hardlink` actions in deterministic order without following symlinks or crossing mount points.
- Collapses regular-file hard-link groups into one payload path plus aliases inside the prototype, rejecting hard-link groups that reach outside the prototype.
- Sets ownership to `root` by default (`--owner` and `--group` pick another account) and captures Linux file capabilities from executable inodes.
- Rejects namespaced capability sets, hard-linked symlinks, unsupported permission bits or filesystem objects, other extended attributes on regular files or directories, and any `var` tree (see [Packages never ship /var](#packages-never-ship-var-declare-it-with-tmpfilesd-and-sysusersd)).

</details>

## Generated shared-library dependencies

You never write shared-library capability dependencies by hand; publication rejects any authored manifest that contains a `cap/elf/` name. Instead, publication inspects every ELF payload in the package and writes exact library capabilities into the signed manifest.

For example, a program linked against SQLite and glibc alongside the SQLite package produces lines like:

```text
provides "cap/elf/x86_64/libsqlite3.so.0"
require-capability "cap/elf/x86_64/libc.so.6/GLIBC_2.34"
require-capability "cap/elf/x86_64/libsqlite3.so.0"
```

A shared object shipped at `DIR/SONAME` (where `SONAME` is its `DT_SONAME` and `DIR` is a standard library directory) provides `cap/elf/ABI/SONAME`, plus `cap/elf/ABI/SONAME/VERSION` for every GNU symbol version node it defines. Any ELF binary whose `DT_NEEDED` names a library not shipped in the same package (checked via `DT_RUNPATH`, `DT_RPATH`, and standard library directories) requires that capability, or `cap/elf/ABI/SONAME/VERSION` for each non-weak GNU symbol version node it needs (since a version node implies its soname).

### ABI names and standard library directories

CPS derives the `ABI` prefix from the ELF machine, class, and byte order (so a 32-bit library can never satisfy a 64-bit binary with the same soname) and uses a fixed list of standard library directories so every build worker and publisher computes identical declarations. Only unconditional actions participate.

<details markdown="1">
<summary>Supported ABI names, library directories, and scope rules</summary>

- Known `ABI` names: `x86_64`, `i686`, `x32`, `aarch64`, `aarch64_be`, `arm`, `riscv64`, `riscv32`, `ppc64le`, `ppc64`, `s390x`, and `loongarch64`. Other targets fall back to `elfCLASSORDER-MACHINE` (such as `elf32be-8`).
- Fixed library directories: `/usr/lib`, `/lib`, `/usr/lib64`, `/lib64`, `/usr/lib32`, `/lib32`, plus `x86_64-linux-gnu`, `i386-linux-gnu`, `aarch64-linux-gnu`, and `arm-linux-gnueabihf` under `/usr/lib` and `/lib`.
- An action carrying the same `architecture` as the package counts as unconditional (for example, `architecture="x86_64"` inside an `x86_64` package). Files guarded by a facet or variant neither provide nor require `cap/elf/` capabilities.
- A file starting with the ELF magic bytes that is not a valid ELF executable or shared object (like a malformed test fixture) is treated as ordinary data and flagged as a diagnostic by `cps manifest dependencies`.

</details>

### Previewing and fixing generated declarations

Preview what publication will generate from your manifest and prototype tree (each requirement includes a comment naming the files that need it):

```sh
cps manifest generated --proto proto tool.kdl
```

Because these declarations come directly from the payloads, fix unexpected output by adjusting the packaged files or manifest:

| Situation | What to do |
| --- | --- |
| A library outside the library directories, such as `/usr/lib/app/`, provides nothing, and a consumer in another package that reaches it through `DT_RUNPATH` gets a requirement nothing provides. | Ship the library in a library directory, or ship it and its consumers in one package. |
| A library has no `DT_SONAME`. | It provides nothing. Link it with `-Wl,-soname,NAME`. |
| An interpreter, or a `DT_NEEDED` entry spelled as a path, needs one file at one path. | Declare `require` on the package that ships it. [`manifest dependencies`](#reviewing-runtime-dependencies) suggests the line. |
| A program needs a minimum version of a library package. | Add `require "library/sqlite" version=">=3.54.1-1"` beside the generated requirement. |
| Content selected by a facet or variant needs a library. | Put it in a separate package with its own dependencies. |

### How builds, publication, and the solver use them

During `cps build`, CPS generates these declarations from the output tree and signs the resulting manifest digest into the build attestation; publication re-generates them from the stored payloads and requires an exact digest match. The solver treats `cap/elf/` capabilities like any other capability, refusing to drop or replace the last provider of a required soname or symbol version node until a replacement supplies it.

The [transaction check](../client/images.md#shared-library-regressions) catches what capabilities alone cannot: ELF interpreters, facet changes, `DT_RUNPATH` shadowing, and faceted or varianted content. After a soname bump, run [`cps recipe rebuilds`](orchestration.md#plan-rebuilds-after-a-change) to find every package that needs rebuilding.

### Reviewing runtime dependencies

Before publishing, check your manifest and prototype tree against your target image's pinned catalogs:

```sh
cps manifest dependencies --proto proto --config image.kdl \
    --catalog "canopa=$canopa_catalog_sha256" \
    --catalog "extras=$extras_catalog_sha256" tool.kdl
```

The output has two parts:

1. A comment block showing the `cap/elf/` declarations publication will generate and which catalog packages satisfy them. Do not copy these into your manifest. Unmet generated requirements emit diagnostics (and name any catalog package shipping a matching file outside the standard library directories).
2. Suggested direct `require` lines for everything publication cannot generate automatically: ELF interpreters, path-spelled `DT_NEEDED` entries, libraries needed by faceted or varianted files, and executable script shebangs. Each suggestion lists the exact version, provider ID, and requesting files so you can review it before adding it to `package`.

Missing or ambiguous providers and unsupported inputs emit diagnostics and exit with status `3` (see [exit statuses](../reference/exit-status.md)) while still printing every resolved suggestion.

> **Tip:** Run `cps manifest dependencies --check` in package CI before publishing. `--check` confirms every external path-based provider has a matching direct `require` and every generated requirement has a provider; it prints only what is missing and fails on missing or ambiguous providers, unsupported inputs, or declared version ranges that exclude the detected provider. The release profile ELF check then validates the final composition and ABI.

<details markdown="1">
<summary>Catalog selection and shebang search details</summary>

- Pass one exact `--catalog` digest for each publisher in `image.kdl`. CPS uses the configured local repositories or metadata caches, architecture, variants, and facet rules, considering the newest active version of each package from the first eligible publisher (always reading the pinned catalogs even if repositories moved ahead).
- Path resolution handles `$ORIGIN` search paths for faceted or varianted libraries, plus executable script shebangs including `env NAME` and simple unquoted `env -S NAME ARGS`. Repeat `--path-dir` to configure the `env` search order (default: `/usr/bin`, then `/bin`). Paths delivered by the prototype itself are satisfied locally.

</details>

## Filesystem actions

All manifest paths are relative to the image root with no leading `/`. Every action except `hardlink` accepts `owner` and `group`, both defaulting to `root` (see [Owners and groups](#owners-and-groups)).

| Action | Properties |
| --- | --- |
| `file PATH` | `mode`, and optionally `preserve=#true` for [configuration](#move-preserved-configuration), `original-name`, and `capabilities`. |
| `dir PATH` | `mode`. Declare a directory when it needs custom metadata or must exist while empty. |
| `symlink PATH` | `target`, written as the link's contents. |
| `hardlink PATH` | `target`, an image-relative path to an immutable `file` in the same package, which supplies ownership, mode, and content. |

Every filesystem action also accepts `facet`, `architecture`, and `variant.NAME` [selectors](#facets-and-variants). A `hardlink` target must always be selected whenever the link is, meaning the target has either no facet or the same facet, and its variants are a subset of the link's. See [IPS hard-link actions](https://docs.oracle.com/cd/E53394_01/html/E54820/pkgterms.html).

### Key behaviors to know

Marking a config file `preserve=#true` keeps local edits alive across upgrades and package ownership transfers at the same path. Removing the package leaves a modified file behind and remembers its identity so a later reinstall can reclaim it. Whenever the vendor copy changes, CPS stages the new vendor file under `/usr/lib/sysimage/cps/config-updates/<revision>/` inside the image.

Multiple packages can declare the same directory as long as their metadata matches identically, and undeclared parent directories are created automatically. When no package owns a CPS-created directory anymore, CPS prunes it only if it is empty and its metadata still matches (leaving pre-existing directories and ones with local files or extended attributes alone). Explicitly declared directories can have their metadata updated in place while they still match the installed declaration; unmanaged or locally altered directory metadata must already match the selected action.

During live upgrades, transactions write each package's files after the packages it depends on (including providers of `require-capability` and generated `cap/elf/` capabilities). Inside a package, shared libraries are written first and executables last, and removals run in reverse order after all new files are in place. Declare runtime dependencies completely so programs started mid-upgrade always find their libraries.

### Packages never ship /var; declare it with tmpfiles.d and sysusers.d

> **Warning:** No action may name `var`, `.cps`, or `usr/lib/sysimage/cps` (or anything under them). CPS rejects those paths everywhere: at parse and validation time, in `manifest generate --proto`, when a build installs into `$DESTDIR/var`, and at publication. Trigger `output` and `watch` patterns cannot name `/var` either.

`/var` holds persistent runtime data (logs, databases, spools, caches). On a Btrfs system, a single `/var` subvolume is mounted into every [boot environment](../setups/btrfs.md#share-var-between-boot-environments) so state survives rollbacks and cleanup. Because `/var` does not belong to any image, CPS never writes there; every image starts with `var` as an empty mount point.

Instead, ship declarative systemd files under `/usr` to create any accounts and `/var` paths your package needs:

```kdl
schema-version 1 kind="package-manifest"
package "service/example" publisher="canopa" version="1.0.0-0" {
    file "usr/lib/sysusers.d/example.conf" mode="0644"
    sysusers "example.conf"
    file "usr/lib/tmpfiles.d/example.conf" mode="0644"
    tmpfiles "example.conf"
    file "usr/share/factory/var/lib/example/seed.db" mode="0644"
}
```

```text
# usr/lib/sysusers.d/example.conf
u example - "Example daemon" /var/lib/example

# usr/lib/tmpfiles.d/example.conf
d /var/lib/example 0750 example example -
d /var/log/example 0750 example example -
```

`systemd-sysusers.service` and `systemd-tmpfiles-setup.service` apply these rules at every boot before services start, so fresh installs, rollbacks, and empty `/var` subvolumes all get what they need. Installing on a running system creates them immediately, while staged or offline roots defer `/var` rules to first boot (see [offline systemd actions](systemd.md#offline-systemd-actions)).

For initial seed files, ship them under `usr/share/factory/var` and copy them with a `tmpfiles.d` `C` rule (which copies only when the target is missing), or let services create their own directories with systemd's `StateDirectory=`, `CacheDirectory=`, and `LogsDirectory=`. Because `/var` outlives any single boot environment, keep on-disk data formats readable by the previous version until a trial boot is accepted (see [shared state](../setups/btrfs.md#health-checks-and-shared-state)), and put [trigger](triggers.md#common-triggers)-rebuilt caches under `/usr` or `/etc`.

### Owners and groups

Always use account names rather than numeric UIDs or GIDs. `owner` and `group` default to `root`, so set them only for non-root accounts. When a file belongs to a service account, declare that account in the package's own `sysusers.d` file:

```text
# usr/lib/sysusers.d/example.conf
u example - "Example daemon" /var/lib/example
```

```kdl
file "usr/lib/sysusers.d/example.conf" mode="0644"
sysusers "example.conf"
file "etc/example/secret.conf" mode="0640" group="example" preserve=#true
```

> **Warning:** A package that ships `/etc/passwd` or `/etc/group` itself cannot also own files by an account it adds there. Declare the account in `sysusers.d` instead.

<details markdown="1">
<summary>Account name syntax, dynamic IDs, and unprivileged images</summary>

- Account names must start with an ASCII letter or `_`, contain only ASCII letters, digits, `_`, and `-` (up to 31 bytes), and may end with a single `$`.
- Each image resolves names against its own `/etc/passwd` and `/etc/group`, allowing dynamic IDs that differ across images.
- If a transaction installs a file owned by an account that does not exist yet, CPS runs the transaction's `sysusers.d` files before writing any files and then resolves the names; any unresolved name aborts the transaction before touching the image.
- `cps verify` flags files whose owner or group no longer maps to the manifest's account name (a bare numeric ID with no entry never matches).
- An image created without root writes all files as the calling user (and `verify` checks that mapping); root restores manifest ownership when it [adopts](../client/images.md#who-may-use-an-image) the image.
- See [sysusers.d](https://www.freedesktop.org/software/systemd/man/latest/sysusers.d.html) and [UIDs and GIDs in systemd](https://systemd.io/UIDS-GIDS/).

</details>

### Filesystem permissions

Write `mode` as four octal digits:

- Directories allow sticky (`1777` for shared temp dirs) and setgid (`2775` for shared group dirs). Setuid directories are rejected.
- Regular files allow setuid and setgid (`4755`, `2755`, `6755`) only when the file is a root-owned executable with no group or other write bits, `preserve` disabled, and no Linux file capabilities. Sticky regular files are rejected.
- Hard links inherit their target file's permissions.

<details markdown="1">
<summary>Runtime probing, in-place directory updates, and permission tests</summary>

- CPS applies ownership before permissions, checks that the filesystem kept the requested mode, and stages privileged files privately before atomic publication. Before journaling a transaction, it probes setid file and setgid directory support to catch Linux silently stripping setgid without group membership or `CAP_FSETID` (see [Linux chmod behavior](https://man7.org/linux/man-pages/man2/chmod.2.html)).
- Upgrades update an explicitly declared directory's ownership and mode in place while keeping its contents, provided current metadata still matches the installed declaration. Local metadata edits pause the upgrade for review (`cps repair` restores the installed declaration). Both directory updates and privileged file replacements resume cleanly from the journal offline.
- Run `tests/file-modes-vm.sh` (with the QEMU and kernel overrides) to verify setuid/setgid execution, sticky deletion, group inheritance, failure without `CAP_FSETID`, interrupted offline recovery, repair, isolated root clones, and privilege removal on upgrade. Run `tests/boot-image.sh` to verify permission bits in an offline Btrfs disk image.

</details>

### Linux file capabilities

Use `capabilities` to grant narrow privileges to an executable instead of making it setuid root:

```kdl
file "usr/bin/ping" mode="0755" capabilities="cap_net_raw=ep"
```

The file must be a root-owned executable that is not writable by group or other, has no setuid or setgid bits (`mode` mask `06000`), and is not marked `preserve=#true`. Hard links share their target's capabilities.

<details markdown="1">
<summary>Capability syntax and runtime/build requirements</summary>

- Syntax: comma-separated capability names followed by `=` and permitted (`p`) or inheritable (`i`) flags, with spaces separating clauses that have different flag sets. Because the effective flag (`e`) applies to the whole file, include it in every clause when needed. Use `capabilities="="` for an explicit empty set. See [Linux capabilities](https://man7.org/linux/man-pages/man7/capabilities.7.html).
- Reading or writing capabilities requires an unmapped UID namespace, and applying them requires `CAP_SETFCAP` (probed in staging before journaling). `cps verify` checks installed capabilities and flags unexpected ones on ordinary files. Build workers can attest manifests with capabilities while materializing toolchains without those privileges.

</details>

## Facets and variants

Instead of splitting every project into `-devel`, `-doc`, `-lang`, and `-debuginfo` subpackages, tag individual `file`, `dir`, `symlink`, and `hardlink` actions inside one package with a **facet** (optional content) or **variants** (mutually exclusive alternatives):

```kdl
file "usr/include/sqlite3.h" mode="0644" facet="devel"
symlink "usr/lib/libsqlite3.so" target="libsqlite3.so.0" facet="devel"
file "usr/share/locale/fr/LC_MESSAGES/sqlite.mo" mode="0644" facet="locale.fr"
file "usr/lib32/libsqlite3.so.0" mode="0755" facet="isa.i686"
symlink "lib64" target="usr/lib" architecture="x86_64"
symlink "etc/init.conf" target="../usr/lib/init/container.conf" variant.container="true"
symlink "etc/init.conf" target="../usr/lib/init/metal.conf" variant.container="false"
```

Any facet unmatched by an image rule is enabled by default, except `debug.*` and `isa.*`, which stay off unless the image enables them. Group related facets under a shared prefix (like `locale.*` or `doc.*`) so images can toggle them with trailing wildcards.

A `variant.NAME="VALUE"` selector includes the action only when the image sets that variant to that value (`#true`/`#false` mean `"true"`/`"false"`, and `architecture="x86_64"` is shorthand for `variant.architecture="x86_64"`). Installing a package that references a variant the image does not set fails resolution, so only publish a variant alongside images that define it.

Images can configure facets globally or per package, and changing facets or variants recomposes installed packages offline without re-running the solver. See [facets and variants on an existing image](../client/configuration.md#facets-and-variants-on-an-existing-image).

<details markdown="1">
<summary>Facet naming syntax and sharing a path across variants</summary>

- Facet names have one or more dot-separated components of lowercase ASCII letters, digits, `_`, and `-`, each starting with a letter or digit (e.g., `devel`, `doc.man`, `locale.pt_br`, `debug.symbols`). Each action can have at most one facet.
- If an action carries multiple `variant.*` selectors, all of them must match.
- Multiple actions may share one path only when every pair requires different values of the same variant so no image can select both; differing facets are not enough because both facets can be enabled together. Because publication reads file payloads from the prototype at their manifest path, put distinct payloads at distinct paths and switch between them with variant-selected symlinks (like `etc/init.conf` above).

</details>

### Choosing between a facet, a package, and a variant

| Use | When | Examples |
| --- | --- | --- |
| Facet | Optional content inside one package. It never adds dependencies. | `devel` headers and `.so` links, `doc.man`, `locale.fr`, static libraries, `debug.symbols`, `isa.i686` multilib objects |
| Separate package | The content is installed or removed on its own, or has its own dependencies. | A runtime library split from its compiler, a plugin that requires another service, a daemon split from its client library |
| Variant | A mutually exclusive property of the image selects between alternatives. | `architecture`, a container or bare-metal layout |

Ship 32-bit multilib objects as `isa.*` facets of the 64-bit package (just as illumos ships both in one package). Headers that include other headers still belong in a `devel` facet, because clients can apply a per-package facet rule across a package's entire dependency closure with [`--with-dependencies`](../client/configuration.md#per-package-facet-rules).

CPS has no subpackages: when one build genuinely produces two independently installable units or units with different dependencies, have the recipe [publish several ordinary packages](builds.md#building-several-packages-from-one-recipe).

### Example: debug symbols

Debug symbols are optional content belonging to the package that ships the stripped binary and add no dependencies, so they live in the `debug.symbols` facet rather than a separate package or variant:

```kdl
file "usr/bin/editor" mode="0755"
file "usr/lib/debug/.build-id/87/8fa85a7e413fb286f8caa40d1d5d63f1680a04.debug" mode="0644" facet="debug.symbols"
```

You do not write these paths by hand: `cps build` creates them automatically when it [strips shipped objects](builds.md#stripping-and-debug-information). Because `debug.*` facets start off, developers can turn symbols on for one package or the whole image without changing installed packages:

```sh
cps facet set --root image apps/editor:debug.symbols=true
cps facet set --root image 'debug.*=true'
```

By contrast, a debug build of the entire system replaces binaries instead of adding sidecar files, so that would be a variant.

## Mediated links

When several packages offer competing implementations of the same command (like `usr/bin/editor`), let them install side by side and mediate which one owns the shared symlink:

```kdl
symlink "usr/bin/editor" target="my-editor"
mediate "usr/bin/editor" group="editor" priority=20
```

Only the selected package's links are materialized for the group. By default CPS picks the highest priority (package name breaks ties), and users can inspect or override choices with `cps mediator list` and [`cps mediator set`](../client/configuration.md#choose-the-provider-of-a-mediated-link).

<details markdown="1">
<summary>Mediator syntax and conflict rules</summary>

- `group` uses single-component publisher-name syntax, and `priority` is an optional signed 32-bit integer (default `0`). One package can mediate several links under one group with a single priority.
- Every package declaring a mediated link claims that path whether or not it is currently selected. Another package can share the path only inside the same mediator group; any package shipping an ordinary file, directory, or link at or beneath the mediated path (or a file at its parent directory) conflicts with every package in the group so conflicts never depend on which provider is active.

</details>

## Change the file layout between versions

A new package version can change a path's type, such as turning `bin` from a directory into a symlink to `usr/bin` during a `/usr` merge, or turning a file or symlink into a directory. Clients swap old and new objects atomically in one transaction (see [path transitions](../client/images.md#replace-a-directory-with-a-file-or-symlink)).

For example, if `system/filesystem` `1.0.0-0` shipped `dir "bin"` and `file "bin/sh"`, version `2.0.0-0` can move the shell and convert `bin` to a symlink:

```kdl
schema-version 1 kind="package-manifest"
package "system/filesystem" publisher="canopa" version="2.0.0-0" {
    dir "usr/bin" mode="0755"
    symlink "bin" target="usr/bin"
    file "usr/bin/sh" mode="0755"
}
```

The transaction plan displays `Replace bin with a symbolic link to usr/bin`. Before shipping a directory replacement, check three things:

1. Evacuate every package from the directory. Stop shipping any paths inside it, and publish updated versions of any other packages that still install files there (the solver treats older versions as path conflicts, upgrading them together or holding back and reporting the conflict if the new version is requested explicitly).
2. Expect plans to stop if local files remain. CPS never silently deletes or moves unmanaged files, locally modified preserved configuration, or retained configuration inside the replaced directory; it lists every blocking path so the administrator can move or remove them (or run `revert`) and re-plan.
3. Relocate edited configuration out of the replaced directory using [`original-name`](#move-preserved-configuration) so user edits migrate cleanly.

Similarly, when replacing a file with a directory, any preserved file at that path must still match its vendor contents or the plan stops to protect local edits.

## Move preserved configuration

When you rename a configuration file, or move it into another package from the same publisher, set `original-name` on the new `file` action using `ORIGINAL_PACKAGE:ORIGINAL_PATH`:

```kdl
file "etc/canopa/session/preferences.conf" mode="0600" preserve=#true original-name="desktop/session:etc/canopa/preferences.conf"
```

Keep that same `original-name` value across any later moves, and make sure the transaction retires the old path while the new path is unclaimed. If the user edited the old file, CPS moves their edited contents and extended attributes to the new path with the new metadata and stages the new vendor defaults for review. A locally deleted file stays absent at the new path with vendor defaults staged, an untouched vendor file gets the new vendor defaults directly, and on staged upgrades the previous boot environment keeps its config at the old path. See [IPS configuration migration](https://docs.oracle.com/cd/E26502_01/html/E21383/glyuz.html) for background.

## Require a trial boot

If a package updates critical early-boot or core runtime components that should be verified by booting into a new boot environment, set `requires-reboot=#true` on `package`:

```kdl
schema-version 1 kind="package-manifest"
package "system/example-runtime" publisher="canopa" version="1.0.0-0" requires-reboot=#true {
    file "usr/lib/libexample.so.1" mode="0644"
}
```

Whenever a system command installs, replaces, or removes a marked package, CPS stages the entire transaction (including dependency changes) in a new boot environment. On replacement, CPS checks both the installed and selected manifests; an unchanged marked package does not trigger staging. The property defaults to `#false`, and distribution `stage-package` rules and boot-path checks still apply. See [Boot operations](../setups/boot-operations.md).
