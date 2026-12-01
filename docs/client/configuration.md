# Manage image configuration and package preferences

[Documentation](../README.md) · [Clients](README.md)

CPS lets you hold back individual package versions, turn optional content like
documentation or debug symbols on and off, review updated vendor config files,
and choose default providers for shared commands like `/usr/bin/editor`.

Every command below except `config resolve` runs directly on a running system
(omit `--root`, run with `sudo`) or on an offline directory image (pass
`--root DIR`). Like `install`, each mutating command previews its plan and asks
for confirmation; pass `-y` to skip the prompt or `-n --save-plan PLAN` to save
the plan for later (see
[Save, review, and apply a plan](images.md#save-review-and-apply-a-plan)).

## On this page

- [Freezing package versions](#freezing-package-versions)
  - [Freezing by version or before installation](#freezing-by-version-or-before-installation)
- [Facets and variants on an existing image](#facets-and-variants-on-an-existing-image)
  - [Facet rules and precedence](#facet-rules-and-precedence)
  - [Per-package facet rules](#per-package-facet-rules)
  - [Restoring debug symbols for static archives](#restoring-debug-symbols-for-static-archives)
  - [Changing variants](#changing-variants)
- [Reviewing configuration updates](#reviewing-configuration-updates)
- [Choose the provider of a mediated link](#choose-the-provider-of-a-mediated-link)

## Freezing package versions

If you need to hold a package at its current version while testing a driver or
waiting on a bug fix, freeze it with a short reason:

```sh
sudo cps freeze --reason "Validate graphics compatibility" library/libdisplay
cps list --frozen
sudo cps unfreeze library/libdisplay
```

Freezing and unfreezing work offline and leave files on disk untouched. Other
packages continue upgrading whenever dependencies allow, while a signed profile
update that conflicts with your freeze stops and prints your reason. Freezes
carry over into staged boot environments and survive package removal so a later
reinstall stays pinned.

### Freezing by version or before installation

You can freeze a package before installing it by naming `NAME@VERSION`. A
freeze holds one exact package ID and records the version as spelled; on an
installed package, an explicit version must match the installed release and
records the installed spelling (`library/libdisplay@2.0.0` freezes an installed
`2.0.0-0` at `2.0.0-0`; see
[package selectors](queries.md#package-selectors-and-versions)). Publisher
selectors check the installed package, while the stored constraint applies to
the name and version (following
[IPS package freezes](https://docs.oracle.com/cd/E26502_01/html/E28984/gilfr.html)).

<details markdown="1">
<summary>Running the freeze test suite in a source checkout</summary>

Run `tests/package-freezes.sh` to exercise end-to-end freeze behavior (set
`CPS_TEST_BINARY` to test a packaged binary).

</details>

## Facets and variants on an existing image

Instead of splitting every package into `-dev`, `-doc`, and `-dbg` subpackages,
CPS uses **facets** and **variants** to filter files inside installed packages
without adding or removing packages:

- A **facet** toggles optional files such as headers and `.so` links (`devel`),
  man pages (`doc.man`), locales (`locale.fr`), debug symbols
  (`debug.symbols`), or 32-bit multilib libraries (`isa.i686`).
- A **variant** is a mutually exclusive property of the whole image, like
  `architecture` or `container`, that selects between alternative files.

Content that needs to be installed on its own or pulls in extra dependencies is
always a separate package (see
[facets, packages, and variants](../concepts.md#facets-separate-packages-and-variants)).

Inspect active rules and change them on the fly:

```sh
cps facet list
cps facet list locale.fr debug.symbols
cps facet list --package library/sqlite
sudo cps facet set doc.man=true 'locale.*=false' locale.fr=true
```

`facet list` prints every rule (`local` or built-in `default`), or the
effective value and deciding rule when you name specific facets (`--package`
resolves one installed package; add `--json` for scripts).

`facet set` plans offline from installed manifests, recomposes only affected
packages (`Recompose PACKAGE`), runs matching triggers, and fetches any newly
enabled payloads. The rules also apply to packages you install later. On a
running system, `facet set` and `variant set` apply live unless a changed path
needs a reboot (pass `--stage` to always stage, or test against a
[captured root](../setups/btrfs.md#capturing-a-running-btrfs-root)).

<details markdown="1">
<summary>What happens to edited config files when toggling facets</summary>

Disabling a facet records the identity and fingerprint of any edited or locally
deleted config file it leaves behind. Re-enabling can reclaim the matching
file, restore a pending vendor proposal, or follow an `original-name` rename.
If the file changed in the meantime, CPS reports a conflict — move the changed
file aside and plan again to install the vendor copy.

</details>

### Facet rules and precedence

Name a facet exactly (`doc.man`), with a trailing wildcard (`locale.*`, which
matches `locale.fr` and `locale.fr.ca` but not `locale`), or with `*`. Set it
to `true`, `false`, or `default` (to clear your local rule).

Following IPS, CPS picks the winning rule in this order (within each level, an
exact name beats a wildcard, and a longer prefix beats a shorter one):

1. The package's own rules (exact name beats `PREFIX/*`).
2. Per-package rules inherited via `--with-dependencies`.
3. Image-wide rules.
4. Built-in defaults: `debug.*=false` and `isa.*=false`.
5. Otherwise, enabled (`true`).

Because `debug.*` and `isa.*` default to off, debug symbols and multilib files
are excluded on new images until you opt in (`sudo cps facet set 'debug.*=true'`
or `isa.i686=true`). You can also set initial rules with `cps image create
--facet` and `--variant`, or in `image.kdl`:

```kdl
facet "devel" #false
facet "locale.*" #false
facet "locale.fr" #true
facet "devel" #true package="library/sqlite" with-dependencies=#true
variant "container" #true
```

### Per-package facet rules

Often you only want headers or debug symbols for one package rather than the
whole system. Prefix any rule with `PACKAGE:` or `PREFIX/*:` (package names use
`/`, facets use `.`, and neither contains `:`):

```sh
sudo cps facet set devel=false library/sqlite:devel=true
sudo cps facet set --with-dependencies library/sqlite:devel=true
sudo cps facet set 'apps/editor:debug.symbols=true'
sudo cps facet set library/sqlite:devel=default
```

Because C and C++ headers often `#include` headers from their dependencies,
passing `--with-dependencies` (or `with-dependencies=#true` in KDL) extends a
per-package rule to that package's installed dependency closure.

<details markdown="1">
<summary>Dependency propagation, collisions, and profile images</summary>

- `--with-dependencies` follows `require`, `require-capability`, `require-any`,
  and `conditional` dependencies to installed packages (skipping
  recommendations, incorporations, and exclusions). A dependency's own rule
  wins over an inherited one, and `cps facet list --package` labels inherited
  rules as `RULE (dependency of PACKAGE)`.
- The closure tracks later installs and removals automatically. If inherited
  rules cause a file collision, the solver tries another version or alternative
  without adding unrequired packages; if two inherited rules disagree on one
  dependency, the plan stops until you set an explicit rule on that dependency.
- On a signed release profile image, image-wide facets and variants are locked
  by the profile. Per-package rules work on locally installed packages, but any
  rule reaching a profile-protected package is refused unless the profile
  declares `allow-facet-override` for that facet (see
  [Facet rules on profile images](profiles.md#facet-rules-on-profile-images)).

</details>

### Restoring debug symbols for static archives

When `debug.symbols` is enabled, separate debug files for executables and
shared libraries install under `/usr/lib/debug/`. Static archives (`.a`) and
relocatable objects (`.o`) ship compact `.cps-debug` delta files instead so
they don't duplicate code sections. Reconstruct a full unstripped archive or
object whenever you need to link with debug info:

```sh
cps debug restore /usr/lib/libexample.a \
  --symbols /usr/lib/debug/usr/lib/libexample.a.cps-debug \
  -o libexample-debug.a
```

CPS verifies both the stripped input digest and the reconstructed output digest
recorded in the `.cps-debug` file before writing `libexample-debug.a`.

### Changing variants

Check active variants (including the built-in `architecture`, fixed at image
creation) or toggle custom variants such as `container`:

```sh
cps variant list
sudo cps variant set container=true
sudo cps variant set --unset container
```

`variant list` accepts `--json`. `variant set` works like `facet set`, planning
offline and recomposing affected packages. If you try to install a package that
requires a variant your image hasn't set, CPS stops and names the missing
variant.

## Reviewing configuration updates

When an upgrade ships new vendor defaults for a preserved configuration file
you edited or deleted locally, CPS keeps your version and stages the new vendor
copy for review.

List pending updates and inspect the diff right away, then resolve the proposal
on an inactive root (`--root`, such as a staged or captured boot environment):

```sh
cps config list --root staged
cps config diff --root staged /etc/canopa/session/preferences.conf
cps config resolve --root staged --take vendor etc/canopa/session/preferences.conf
```

`config list` accepts `--json`. `config diff` accepts paths with or without a
leading `/`, compares against the verified vendor copy (or the newest saved
`/etc` merge copy with `--saved`) using `/usr/bin/diff`, treats a locally
deleted file as empty, and exits with `0` when identical, `3` when different,
or `1` on error (see [exit statuses](../reference/exit-status.md)).

`config resolve` requires an inactive `--root` and a **root-relative path
without a leading `/`** (such as `etc/canopa/...`). Pass `--take vendor` to
replace your file with the verified vendor copy (or restore a deleted file,
completely offline), or `--take local` after merging by hand to keep your
version and dismiss the proposal. Future vendor changes can still queue new
proposals, and older copies remain archived.

<details markdown="1">
<summary>Metadata updates, ACLs, older images, and directory transitions</summary>

- When an upgrade updates permissions or ownership on an edited file, CPS
  writes a new inode combining your contents with the package metadata, copying
  extended attributes before setting permissions so the POSIX ACL mask follows
  the new mode ([`acl(5)`](https://man7.org/linux/man-pages/man5/acl.5.html)).
  Existing hard-link aliases keep their original inode.
- On images created before review tracking, CPS finds vendor copies matching
  the current installed defaults. Resolving on a staged root before export
  preserves its package revision and boot lineage.
- An edited config file inside a directory that a release replaces with a file
  or symlink stops the plan (see
  [path transitions](images.md#replace-a-directory-with-a-file-or-symlink))
  unless the maintainer declared `original-name`
  ([Move preserved configuration](../maintainer/manifests.md#move-preserved-configuration)).

</details>

## Choose the provider of a mediated link

When several installed packages can supply the same shared symlink (such as
`/usr/bin/editor`), a **mediator** picks which one is active (see
[mediated links](../maintainer/manifests.md#mediated-links)).

List mediators (`--json` supported) and set your preferred provider:

```sh
cps mediator list
sudo cps mediator set editor editors/basic
```

Omit the provider (`sudo cps mediator set editor`) to return to automatic
selection. If you remove your preferred package, CPS switches to the next
available provider and switches back automatically if you reinstall it. Image
locks and staged boot environments carry mediator preferences forward.
