# Write a package manifest

[Documentation](../README.md) · [Package maintainers](README.md)

A **package manifest** describes one version of one package: its metadata, its dependencies, and every file, systemd action, or trigger it installs. Because CPS never runs install scripts, the manifest is the complete, auditable record of what a package changes on disk.

You can write a manifest by hand, generate a draft from a staged prototype directory, or let a [build recipe](builds.md) expand it automatically from file patterns. Test new manifests in a disposable [inactive image](../client/images.md). For exact grammar and byte-level serialization rules, see [Format specifications](../reference/formats.md) and [`cps-manifest(1)`](../reference/man/cps-manifest.1).

## On this page

- [Manifest structure](#manifest-structure)
- [Versions](#versions)
- [Dependencies](#dependencies)
- [Generating a manifest from a prototype](#generating-a-manifest-from-a-prototype)
- [Generated shared-library dependencies](#generated-shared-library-dependencies)
- [Filesystem actions](#filesystem-actions)
- [Facets and variants](#facets-and-variants)
- [Mediated links](#mediated-links)
- [Change the file layout between versions](#change-the-file-layout-between-versions)
- [Move preserved configuration](#move-preserved-configuration)
- [Require a trial boot](#require-a-trial-boot)

## Manifest structure

Every manifest is a KDL 2 document starting with `schema-version 1 kind="package-manifest"` and one `package` node. Properties on `package` carry metadata; child nodes declare dependencies, filesystem actions, [systemd and kernel actions](systemd.md), and [triggers](triggers.md):

```kdl
schema-version 1 kind="package-manifest"
package "apps/editor" publisher="canopa" version="2.1.0-1" upstream-version="2.1" summary="A lightweight text editor" license="MIT OR Apache-2.0" homepage="https://editor.example.org/" source-url="https://editor.example.org/releases/editor-2.1.tar.gz" source-repo="https://github.com/example/editor" {
    require "library/libdisplay" version=">=1.4.0-0, <2.0.0-0"
    recommends "apps/editor-help" version=">=2.1.0-0"
    optional "apps/editor-spellcheck" version=">=2.0.0-0" description="Check spelling while typing"
    dir "usr/share/editor" mode="0755"
    file "usr/bin/editor" mode="0755"
    symlink "usr/bin/edit" target="editor"
    file "etc/editor.conf" mode="0644" preserve=#true
    file "usr/share/man/man1/editor.1" mode="0644" facet="doc.man"
}
```

| Property | Meaning |
| --- | --- |
| `package NAME` | Slash-separated package name, such as `apps/editor`. |
| `publisher` | Publisher whose catalog carries the package. Required. |
| `version` | Package [version](#versions). Required unless supplied by a build recipe. |
| `upstream-version` | Free-form upstream label shown by `cps info`. |
| `architecture` | Restricts the whole package to one architecture (such as `x86_64`). Omit for portable or multi-architecture manifests. |
| `summary`, `license` | One-line description and [SPDX license expression](https://spdx.github.io/spdx-spec/v2.3/SPDX-license-expressions/). |
| `homepage`, `source-url`, `source-repo` | Upstream normalized `https://` URLs (without credentials): project homepage, source release download URL, and source repository (VCS). |
| `requires-reboot` | `#true` to [require a trial boot](#require-a-trial-boot). |

Only packages matching an image's `architecture` participate in dependency resolution, and source builds must declare the same target architecture. Because package IDs are unique within a repository, publish the same package name and version for different architectures into separate repositories.

Never write `sha256` or `size` by hand. Publication hashes every payload from the prototype tree, serializes the manifest into [canonical KDL 2.0 form](../reference/formats.md#canonical-manifest-text), and signs its digest. Because published metadata is immutable, changing any field requires bumping the revision and publishing a new version.

## Versions

CPS versions look like `[EPOCH:]RELEASE[-REVISION]` (such as `1:1.3.2-4`, `262.1-1`, or `7.2.14.arch1-1`). Use `EPOCH` only if upstream switches to a scheme that sorts backwards, and use `REVISION` for your own packaging bumps.

> **Warning:** A trailing `-` followed by digits is always parsed as the packaging `REVISION`. If an upstream release ends that way (like ImageMagick's `7.1.1-15`), add an explicit revision: `7.1.1-15-0`.

CPS compares versions like `dpkg`: `EPOCH`, then `RELEASE`, then `REVISION`. Digit runs compare numerically, letters in ASCII order, and pre-release markers (`~`, or `-` before a letter) sort before the final release: `1.0~rc1` < `1.0-rc1` < `1.0` < `1.0b3` < `1.0+b1` < `1.0-15-0` < `1.0.1` < `1.0_1`.

`2.0.0`, `2.0.0-0`, and `0:02.0.0` have the same **meaning** (the same release) for constraints, upgrades, and `@VERSION` selectors. Exact identity, however, uses **spelling**—package IDs, freezes, and signed compositions name one exact string, and plans will not swap between two spellings of the same release unless asked. Pick one convention for your repository (such as always writing `-0`) and stick to it.

## Dependencies

CPS resolves dependencies deterministically with [Resolvo](https://github.com/prefix-dev/resolvo) (following [IPS dependency types](https://docs.oracle.com/cd/E53394_01/html/E54820/dependtypes.html)), re-solving around file conflicts automatically when alternatives exist:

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

> **Note:** Dependencies cannot carry `facet` or `variant` selectors, because facets and variants filter files inside already-selected packages. If optional content brings its own dependencies, ship it as a [separate package](#choosing-between-a-facet-a-package-and-a-variant).

### Version constraints

A `version` property holds comma-separated clauses that must all match, each starting with `>=`, `<=`, `>`, `<`, or `=` (omit `version` to allow any version):

```kdl
require "library/libdisplay" version=">=1.4.0-0, <2.0.0-0"
require "library/libfont" version="= 3.2.1-2"
exclude "library/libdisplay" version="<1.2.0-0"
```

Clauses compare by version meaning (`2.0.0` satisfies `=2.0.0-0`, while `=1.0` does not match `1.0.0`). Bare versions, `==`, and `!=` are rejected. Because pre-releases sort lower than final releases, `>=2.0.0-0` excludes `2.0.0~rc1`; name the earliest pre-release explicitly if you want to allow it.

### Alternatives and conditions

Use `require-any` when any of several interchangeable packages will do, and `conditional` when a package is only needed alongside another package:

```kdl
require-any {
    package "library/spell-hunspell" version=">=1.7.0-0"
    package "library/spell-aspell"
}
conditional "desktop/editor-plugin" version="=2.1.0-1" when="runtime/desktop" when-version=">=46.0-0"
```

Inside `require-any`, CPS keeps a compatible installed alternative when present and otherwise tries alternatives in written order, so list your preferred default first. To make alternatives swappable, have one `exclude` the other: installing one then replaces the other while that one is an automatic dependency. [`cps recipe order`](orchestration.md) builds only that first alternative before the requiring recipe. `conditional` pulls in the target whenever the resulting image contains a matching `when` package (omit `when-version` to match any version), without installing `when` itself.

### Virtual packages

When several packages can fill an abstract role (like a mail transport agent), let providers declare a `cap/` capability with `provides` and consumers depend on it with `require-capability`:

```kdl
provides "cap/mail-transport" version="2.0.0-0"
require-capability "cap/mail-transport" version=">=2.0.0-0"
```

`cap/elf/` is reserved for [generated shared-library dependencies](#generated-shared-library-dependencies). The version on `provides` versions the capability independently of the package version (a versioned `require-capability` requires a matching versioned provider; omitting `version` accepts any provider). CPS prefers already-requested or installed providers, then ascending package name; coexisting providers can share a default command through a [mediator](#mediated-links).

### Recommended packages

Use `recommends` for helpful companions (like help files or plugins) that users get by default but can remove freely:

```kdl
recommends "desktop/editor-help" version=">=2.0.0-0"
```

CPS resolves required packages first, then adds recommendations on a best-effort basis without changing already-selected versions (skipping unavailable or conflicting ones). Recommended packages are marked automatic unless explicitly requested, opt-outs stick across upgrades until the recommendation changes or another package requires it, and clients can skip recommendations with `--no-recommends`.

## Generating a manifest from a prototype

When packaging by hand instead of using a build recipe's [collect rules](builds.md#collecting-installed-files), install into a staging directory, generate a starting manifest, fill in metadata and dependencies, and publish:

```sh
cps manifest generate --proto proto --publisher canopa --version 1.0.0-0 demo/tool > tool.kdl
cps publish manifests --repo repo --proto proto --key private.der tool.kdl
```

`manifest generate` emits `file`, `dir`, `symlink`, and `hardlink` actions deterministically, defaults ownership to `root` (override with `--owner` and `--group`), captures Linux file capabilities, and rejects anything under `var`. Edit the draft to add metadata, dependencies, facets, `preserve=#true`, and systemd declarations before publishing.

## Generated shared-library dependencies

Never write `cap/elf/` dependencies by hand; publication rejects them. Instead, publication inspects every unconditional ELF payload in the package and writes exact library capabilities into the signed manifest:

```text
provides "cap/elf/x86_64/libsqlite3.so.0"
require-capability "cap/elf/x86_64/libc.so.6/GLIBC_2.34"
require-capability "cap/elf/x86_64/libsqlite3.so.0"
```

A shared object in a standard library directory (`/usr/lib`, `/lib`, `/usr/lib64`, `/lib64`, `/usr/lib32`, `/lib32`, and multiarch `*-linux-gnu*` subdirectories) with a `DT_SONAME` provides `cap/elf/ABI/SONAME` plus `cap/elf/ABI/SONAME/VERSION` for each GNU symbol version node it defines. Any ELF binary whose `DT_NEEDED` names a library outside the same package requires that capability (or each non-weak symbol version node it needs). The `ABI` prefix comes from the ELF machine, class, and byte order, and faceted or varianted files do not participate.

Preview what publication will generate with `cps manifest generated --proto proto tool.kdl`, and adjust your packaged files or manifest when output is unexpected:

| Situation | What to do |
| --- | --- |
| A library outside the standard library directories (such as `/usr/lib/app/`) provides nothing, leaving an external `DT_RUNPATH` consumer unmet. | Ship the library in a standard library directory, or ship it and its consumers in one package. |
| A library has no `DT_SONAME`. | Link it with `-Wl,-soname,NAME`. |
| An interpreter or path-spelled `DT_NEEDED` needs one specific path. | Declare `require` on the package that ships it ([`manifest dependencies`](#reviewing-runtime-dependencies) suggests the line). |
| A program needs a minimum version of a library package. | Add `require "library/sqlite" version=">=3.54.1-1"` beside the generated requirement. |
| Content selected by a facet or variant needs a library. | Put it in a separate package with its own dependencies. |

During `cps build`, CPS signs these generated declarations into the build attestation and re-verifies them at publication. The solver refuses to drop the last provider of a required soname or symbol version, while the [transaction check](../client/images.md#shared-library-regressions) catches interpreters, `DT_RUNPATH` shadowing, and faceted content. After a soname bump, run [`cps recipe rebuilds`](orchestration.md#plan-rebuilds-after-a-change).

### Reviewing runtime dependencies

Before publishing, check your manifest and prototype tree against your target image's pinned catalogs (passing one `--catalog` digest per publisher in `image.kdl`):

```sh
cps manifest dependencies --proto proto --config image.kdl \
    --catalog "canopa=$canopa_catalog_sha256" \
    --catalog "extras=$extras_catalog_sha256" tool.kdl
```

The output previews the `cap/elf/` declarations publication will generate (do not copy these into your manifest), followed by suggested direct `require` lines for everything publication cannot generate automatically: ELF interpreters, path-spelled `DT_NEEDED` entries, faceted or varianted libraries, and executable script shebangs (including `env` / `env -S`; override search paths with `--path-dir`). Missing or ambiguous providers emit diagnostics and exit with status `3` ([exit statuses](../reference/exit-status.md)).

> **Tip:** Run `cps manifest dependencies --check` in package CI before publishing to confirm every generated and path-based dependency has a provider.

## Filesystem actions

All manifest paths are relative to the image root with no leading `/`. Every action except `hardlink` accepts `owner` and `group` (default `root`), and every action accepts `facet`, `architecture`, and `variant.NAME` [selectors](#facets-and-variants):

| Action | Properties |
| --- | --- |
| `file PATH` | `mode`, and optionally `preserve=#true`, `original-name`, and `capabilities`. |
| `dir PATH` | `mode`. Declare when a directory needs custom metadata or must exist while empty. |
| `symlink PATH` | `target`, written as the link's contents. |
| `hardlink PATH` | `target`, an image-relative path to an immutable `file` in the same package (which must always be selected whenever the link is). |

Keep three runtime behaviors in mind: `preserve=#true` keeps local edits across upgrades and ownership transfers while staging updated vendor defaults under `/usr/lib/sysimage/cps/config-updates/<revision>/`; multiple packages may declare the same directory if metadata matches identically (undeclared parents are created and pruned automatically); and live upgrades write dependencies before dependents and shared libraries before executables so programs started mid-upgrade find their libraries.

### Packages never ship /var; declare it with tmpfiles.d and sysusers.d

> **Warning:** No action may name `var`, `.cps`, or `usr/lib/sysimage/cps` (or anything under them). CPS rejects those paths everywhere: at parse time, in `manifest generate`, when a build installs into `$DESTDIR/var`, in trigger `watch`/`output` patterns, and at publication.

`/var` holds persistent runtime data shared across [boot environments](../setups/btrfs.md#share-var-between-boot-environments), so every image starts with `var` as an empty mount point. Ship declarative systemd files under `/usr` instead to create accounts and `/var` paths:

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

Installing on a live system applies these rules immediately; inactive and staged images defer `/var` rules to first boot (see [offline systemd actions](systemd.md#offline-systemd-actions)). For seed files, ship them under `usr/share/factory/var` and copy them with a `tmpfiles.d` `C` rule, or let systemd create service directories with `StateDirectory=`, `CacheDirectory=`, and `LogsDirectory=`. Keep `/var` formats readable by the previous version until a trial boot is accepted, and place [trigger](triggers.md#common-triggers)-rebuilt caches under `/usr` or `/etc`.

### Owners and groups

Always use account names rather than numeric UIDs or GIDs, and set `owner` or `group` only for non-root accounts. Declare service accounts in the package's own `sysusers.d` file so CPS creates them before writing files and resolves dynamic IDs cleanly in each image.

> **Warning:** A package that ships `/etc/passwd` or `/etc/group` itself cannot also own files by an account it adds there. Declare the account in `sysusers.d` instead.

### Filesystem permissions and capabilities

Write `mode` as four octal digits. Directories allow sticky (`1777`) and setgid (`2775`), never setuid. Regular files allow setuid/setgid (`4755`, `2755`, `6755`)—or Linux file capabilities such as `capabilities="cap_net_raw=ep"` ([`capabilities(7)`](https://man7.org/linux/man-pages/man7/capabilities.7.html), or `capabilities="="` for an empty set)—only on root-owned, non-preserved executables with no group/other write bits, and never both setid bits and capabilities on the same file. Sticky regular files are rejected. Hard links inherit their target's permissions and capabilities.

## Facets and variants

Instead of splitting every project into `-devel`, `-doc`, `-lang`, and `-debuginfo` subpackages, tag individual filesystem actions inside one package with a **facet** (optional content) or **variants** (mutually exclusive alternatives):

```kdl
file "usr/include/sqlite3.h" mode="0644" facet="devel"
symlink "usr/lib/libsqlite3.so" target="libsqlite3.so.0" facet="devel"
file "usr/share/locale/fr/LC_MESSAGES/sqlite.mo" mode="0644" facet="locale.fr"
file "usr/lib32/libsqlite3.so.0" mode="0755" facet="isa.i686"
symlink "lib64" target="usr/lib" architecture="x86_64"
symlink "etc/init.conf" target="../usr/lib/init/container.conf" variant.container="true"
symlink "etc/init.conf" target="../usr/lib/init/metal.conf" variant.container="false"
```

Every facet starts enabled unless matched by an image rule, except `debug.*` and `isa.*`, which start off. Group related facets under a shared prefix (like `locale.*` or `doc.*`) so images can toggle them with wildcards.

A `variant.NAME="VALUE"` selector includes the action only when the image sets that variant (`architecture="x86_64"` is shorthand for `variant.architecture="x86_64"`), and installing a package referencing an unset variant fails resolution. Multiple actions can share a path only when differing variant values prevent both from being selected together—for distinct payloads, ship them at separate paths and switch via variant-selected symlinks. Changing facets or variants recomposes installed packages offline (see [facets and variants](../client/configuration.md#facets-and-variants-on-an-existing-image)).

### Choosing between a facet, a package, and a variant

| Use | When | Examples |
| --- | --- | --- |
| Facet | Optional content inside one package. Never adds dependencies. | `devel` headers and `.so` links, `doc.man`, `locale.fr`, static libraries, `debug.symbols`, `isa.i686` multilib objects |
| Separate package | Installed or removed on its own, or carries its own dependencies. | Runtime library split from compiler, plugin requiring another service, daemon split from client library |
| Variant | A mutually exclusive property of the image selects between alternatives. | `architecture`, container vs. bare-metal layout |

Headers that include other headers still belong in a `devel` facet, because clients can enable facets across a dependency closure with [`--with-dependencies`](../client/configuration.md#per-package-facet-rules). When one build produces independently installable units or units with different dependencies, [publish several packages from one recipe](builds.md#building-several-packages-from-one-recipe).

### Example: debug symbols

Debug symbols add no dependencies and belong with their stripped binary in the `debug.symbols` facet (`cps build` generates these paths automatically when [stripping shipped objects](builds.md#stripping-and-debug-information)):

```kdl
file "usr/bin/editor" mode="0755"
file "usr/lib/debug/.build-id/87/8fa85a7e413fb286f8caa40d1d5d63f1680a04.debug" mode="0644" facet="debug.symbols"
```

Because `debug.*` starts off, developers turn symbols on only when needed (`cps facet set --root image apps/editor:debug.symbols=true` or `'debug.*=true'`).

## Mediated links

When several packages offer competing implementations of the same command (like `usr/bin/editor`), let them install side by side and mediate which one owns the shared symlink:

```kdl
symlink "usr/bin/editor" target="my-editor"
mediate "usr/bin/editor" group="editor" priority=20
```

Only the selected package's links are materialized. CPS picks the highest `priority` (default `0`, package name breaks ties), and users can override it with [`cps mediator set`](../client/configuration.md#choose-the-provider-of-a-mediated-link). Every package in a mediator group claims the mediated path regardless of which provider is active, so non-member packages cannot ship anything at or beneath it.

## Change the file layout between versions

A new package version can change a path's type—such as turning `bin` from a directory into a symlink to `usr/bin` during a `/usr` merge, or replacing a file with a directory—and clients swap old and new objects atomically in one transaction (see [path transitions](../client/images.md#replace-a-directory-with-a-file-or-symlink)):

```kdl
package "system/filesystem" publisher="canopa" version="2.0.0-0" {
    dir "usr/bin" mode="0755"
    symlink "bin" target="usr/bin"
    file "usr/bin/sh" mode="0755"
}
```

Before replacing a directory, evacuate every package from it (updating any other package that still ships files inside it), expect plans to stop if unmanaged files or modified configuration remain inside it, and relocate edited configuration out of the directory with [`original-name`](#move-preserved-configuration). Similarly, replacing a file with a directory stops if a preserved file at that path has local edits.

## Move preserved configuration

When renaming a configuration file—or moving it into another package from the same publisher—set `original-name` on the new `file` action using `ORIGINAL_PACKAGE:ORIGINAL_PATH`:

```kdl
file "etc/canopa/session/preferences.conf" mode="0600" preserve=#true original-name="desktop/session:etc/canopa/preferences.conf"
```

Keep that same `original-name` across later moves, and retire the old path in the same transaction while the new path is unclaimed. CPS moves user edits and extended attributes to the new path with the new metadata, stages updated vendor defaults for review, keeps a locally deleted file absent, and gives untouched vendor files the new defaults directly.

## Require a trial boot

If a package updates critical early-boot or core runtime components that should be verified in a new boot environment, set `requires-reboot=#true` on `package`:

```kdl
schema-version 1 kind="package-manifest"
package "system/example-runtime" publisher="canopa" version="1.0.0-0" requires-reboot=#true {
    file "usr/lib/libexample.so.1" mode="0644"
}
```

Whenever a system command installs, replaces, or removes a marked package (checking both old and new manifests on replacement), CPS stages the entire transaction in a new boot environment. An unchanged marked package does not trigger staging, and distribution `stage-package` rules and boot-path checks still apply. See [Boot operations](../setups/boot-operations.md).
