# Manage image configuration and package preferences

[Documentation](../README.md) · [Clients](README.md)

CPS lets you hold back individual package versions, turn optional content like
documentation or debug symbols on and off, review updated vendor config files,
and choose default providers for shared commands like `/usr/bin/editor`.

Every command below runs directly on a running system
(omit `--root`, run with `sudo`) or on an offline directory image (pass
`--root DIR`). Mutating commands preview their plan and ask for confirmation;
pass `-y` to skip the prompt or `-n --save-plan PLAN` to save a plan (see
[Save, review, and apply a plan](images.md#save-review-and-apply-a-plan)).

## On this page

- [Freezing package versions](#freezing-package-versions)
- [Facets and variants on an existing image](#facets-and-variants-on-an-existing-image)
  - [Facet rules and precedence](#facet-rules-and-precedence)
  - [Per-package facet rules](#per-package-facet-rules)
  - [Restoring debug symbols for static archives](#restoring-debug-symbols-for-static-archives)
  - [Changing variants](#changing-variants)
- [Reviewing configuration updates](#reviewing-configuration-updates)
- [Choose the provider of a mediated link](#choose-the-provider-of-a-mediated-link)

## Freezing package versions

Hold a package at its current version while testing a driver or waiting on a
fix, list active freezes, and lift them later:

```sh
sudo cps freeze --reason "Validate graphics compatibility" library/libdisplay
cps list --frozen
sudo cps unfreeze library/libdisplay
```

Freezing and unfreezing work offline without touching files. Other packages
keep upgrading whenever dependencies allow, while a signed profile update that
conflicts with a freeze stops and prints your reason. Freezes carry into staged
boot environments and survive package removal so a later reinstall stays
pinned.

You can also freeze a package before installing it with `NAME@VERSION` (an
explicit version on an installed package must match the installed release and
records its installed spelling; see
[package selectors](queries.md#package-selectors-and-versions)).

## Facets and variants on an existing image

Instead of splitting packages into `-dev`, `-doc`, and `-dbg` subpackages, CPS
filters optional files inside installed packages using **facets** and
**variants** (content that needs its own dependencies is still a separate
package; see
[facets, packages, and variants](../concepts.md#facets-separate-packages-and-variants)):

- A **facet** toggles optional files such as headers (`devel`), man pages
  (`doc.man`), locales (`locale.fr`), debug symbols (`debug.symbols`), or
  32-bit multilib libraries (`isa.i686`).
- A **variant** is an image-wide property, like `architecture` or `container`,
  selecting between mutually exclusive files.

Inspect active rules and change them on the fly:

```sh
cps facet list
cps facet list locale.fr debug.symbols
cps facet list --package library/sqlite
sudo cps facet set doc.man=true 'locale.*=false' locale.fr=true
```

`facet list` prints active rules (or the effective value for named facets;
`--json` supported). `facet set` plans offline from installed manifests,
recomposes only affected packages, runs matching triggers, and fetches newly
enabled payloads. On a running system, `facet set` and `variant set` apply live
unless a changed path requires a reboot (pass `--stage` to force staging). If
disabling a facet leaves behind an edited config file, CPS tracks it and
reclaims it if you re-enable the facet later (stopping with a conflict if it
changed further in the meantime).

### Facet rules and precedence

Name a facet exactly (`doc.man`), with a trailing wildcard (`locale.*`), or
with `*`, and set it to `true`, `false`, or `default` (to clear your rule).
Within each level an exact name beats a wildcard and a longer prefix beats a
shorter one:

1. The package's own rules (exact name beats `PREFIX/*`).
2. Per-package rules inherited via `--with-dependencies`.
3. Image-wide rules.
4. Built-in defaults: `debug.*=false` and `isa.*=false`.
5. Otherwise, enabled (`true`).

Because `debug.*` and `isa.*` default to off, opt in explicitly when needed
(`sudo cps facet set 'debug.*=true'` or `isa.i686=true`). You can also set
initial rules with `cps image create --facet` / `--variant` or in `image.kdl`:

```kdl
facet "devel" #false
facet "locale.*" #false
facet "locale.fr" #true
facet "devel" #true package="library/sqlite" with-dependencies=#true
variant "container" #true
```

### Per-package facet rules

Prefix a rule with `PACKAGE:` or `PREFIX/*:` to enable headers or debug symbols
for specific packages rather than the whole system:

```sh
sudo cps facet set devel=false library/sqlite:devel=true
sudo cps facet set --with-dependencies library/sqlite:devel=true
sudo cps facet set 'apps/editor:debug.symbols=true'
sudo cps facet set library/sqlite:devel=default
```

Because C and C++ headers often include headers from dependencies,
`--with-dependencies` (or `with-dependencies=#true` in KDL) extends a
per-package rule across the package's installed dependency closure (tracking
later installs and removals automatically; if two inherited rules disagree on a
shared dependency, set an explicit rule on that dependency). On a signed
release profile image, per-package rules work on local packages, while rules
reaching profile-protected packages require `allow-facet-override` in the
profile (see
[Facet rules on profile images](profiles.md#facet-rules-on-profile-images)).

### Restoring debug symbols for static archives

When `debug.symbols` is enabled, debug files for executables and shared
libraries install under `/usr/lib/debug/`. Static archives (`.a`) and
relocatable objects (`.o`) ship compact `.cps-debug` deltas instead;
reconstruct a full unstripped archive whenever you need to link with debug
info:

```sh
cps debug restore /usr/lib/libexample.a \
  --symbols /usr/lib/debug/usr/lib/libexample.a.cps-debug \
  -o libexample-debug.a
```

CPS verifies both input and reconstructed output digests before writing the
file.

If your publisher serves a debuginfod tree, gdb and other debuginfod clients
fetch debug files by build ID without this facet: set `DEBUGINFOD_URLS` to the
URL the publisher gives (see
[Serve debug symbols over debuginfod](../publisher/debuginfod.md)).

### Changing variants

Check active variants (`architecture` is fixed at image creation) or toggle
custom variants such as `container`:

```sh
cps variant list
sudo cps variant set container=true
sudo cps variant set --unset container
```

`variant set` recomposes affected packages like `facet set`. Trying to install
a package that requires a variant your image has not set stops and names the
missing variant.

## Reviewing configuration updates

When an upgrade ships new vendor defaults for a preserved config file you
edited or deleted locally, CPS keeps your version and stages the new vendor
copy for review. The end of the upgrade and `cps status` say how many files
wait:

```sh
cps config list
cps config diff /etc/canopa/session/preferences.conf
sudo cps config resolve --take vendor /etc/canopa/session/preferences.conf
```

`--take vendor` installs the verified vendor copy, or restores a file you
deleted. `--take local` keeps your file as it is, for example after merging the
changes by hand. Both work offline, and neither saves a backup environment, so
copy local edits you still need before taking the vendor copy.

A few files, such as `/etc/fstab` and `/etc/crypttab`, are read during boot. CPS
doesn't replace those on the running system: `config resolve --take vendor`
refuses and points to `cps revert`, which prepares a new root.

To check every preserved config file against its packaged default, whether
or not an upgrade staged a vendor copy, run `config status`. It lists each
file as `unchanged`, `modified` (contents or metadata), `deleted`, or
`unreadable`, marks those with a pending vendor copy, and exits with `3` when
any file is not `unchanged`. It never prints file contents, and files that
no package marks as preserved configuration are not listed:

```sh
cps config status --json
```

`config list` and `config status` accept `--json`. `config diff` compares
against the verified vendor copy, or the copy that an `/etc` merge saved. It
treats a locally deleted file as empty, and exits with `0` when identical, `3`
when different, or `1` on error (see
[exit statuses](../reference/exit-status.md)).

All of these commands accept `--root` to work on an offline image, such as a
staged root before you activate it (see
[cps-config(1)](../reference/man/cps-config.1)). For edited configs inside a
directory being replaced by a file or symlink, see
[path transitions](images.md#replace-a-directory-with-a-file-or-symlink).

## Choose the provider of a mediated link

When several installed packages can supply the same shared symlink (such as
`/usr/bin/editor`), a **mediator** selects the active one (see
[mediated links](../maintainer/manifests.md#mediated-links)):

```sh
cps mediator list
sudo cps mediator set editor editors/basic
```

Omit the provider (`sudo cps mediator set editor`) to return to automatic
selection. Removing your preferred package falls back to the next available
provider and switches back if you reinstall it. Image locks and staged boot
environments preserve mediator preferences.
