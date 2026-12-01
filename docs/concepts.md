# Concepts and vocabulary

[Documentation](README.md) · [Quickstart](quickstart.md) ·
[CLI reference](reference/README.md)

CPS borrows its core design from illumos IPS and pairs it with signed catalogs,
Btrfs boot environments, and reproducible builds. The first half of this page
covers the ideas every user runs into; the second half covers packaging,
builds, and repository trust for maintainers and publishers.

## On this page

- [Images and transactions](#images-and-transactions)
- [Boot environments](#boot-environments)
- [Selecting content](#selecting-content)
  - [Facets, separate packages, and variants](#facets-separate-packages-and-variants)
- [Packages and dependencies](#packages-and-dependencies)
- [Roles](#roles)
- [Publishers, catalogs, and trust](#publishers-catalogs-and-trust)
- [Release profiles and locks](#release-profiles-and-locks)
- [Builds](#builds)

## Images and transactions

CPS thinks in terms of **images**. An image is a Linux root filesystem paired
with its own package database under `/usr/lib/sysimage/cps`. Keeping the
database inside the root means that whenever you snapshot a root on Btrfs, the
snapshot carries the exact package state matching its files.

Packages never ship anything in `/var`. Every image starts with `var` as an
empty mount point, and packages declare whatever directories or accounts they
need using standard `tmpfiles.d` and `sysusers.d` files so systemd populates
`/var` at boot.

Every change to an image — whether live on `/` or offline with `--root` — runs
as a single recoverable **transaction**. First CPS plans the change against the
current revision, pinning exact signed catalogs and deciding write order. Next
it downloads and verifies the file payloads. Finally it writes a recovery
journal, puts new files in place in dependency order (libraries before the
programs that load them), performs any directory-to-symlink swaps atomically
using `RENAME_EXCHANGE`, runs sandboxed triggers and systemd actions, and
commits the next revision.

Everyday commands like `cps install` and `cps upgrade` run plan, fetch, and
apply in one go. If you prefer to inspect a change first, pass
`-n --save-plan plan.json` and run `cps fetch` and `cps apply` later. If a
transaction stops partway through because of a crash or a failing service,
`cps status` shows where it stopped so you can finish it with `cps resume` or
undo it cleanly with `cps abort`.

Packages you ask for yourself are recorded as **explicit**; dependencies pulled
in on their behalf are **automatic** and can be removed later with
`cps autoremove`. At any time, `cps verify` checks managed files offline
against their signed manifests (`--quick` skips rehashing unchanged files by
checking recorded fingerprints).

See [Manage a running system](client/system.md) and
[Manage an inactive image](client/images.md).

## Boot environments

On an installed Btrfs machine, a **boot environment** pairs a root subvolume
with its kernel, initramfs (or signed Unified Kernel Image), and boot entry on
the EFI System Partition (ESP). Every environment mounts the same shared `/var`
subvolume, so logs, databases, and caches survive upgrades, rollbacks, and
cleanup.

Ordinary package updates apply directly to the running root, after CPS saves an
unselected **backup** snapshot so you can still return to the previous state.
Updates that touch boot-critical paths — such as the kernel, initramfs, or core
runtime — are **staged** into a fresh writable snapshot instead.

A staged snapshot boots first as a **trial** with a limited number of attempts
(two by default with systemd-boot, or one with direct UEFI boot). On clean
shutdown before rebooting, CPS merges any local `/etc` edits made after staging
into the trial and sets conflicts aside for review. Once the trial boots and
passes its health checks, it is **blessed** as **known good**. If it fails, the
system automatically falls back to its previous known-good parent.

At any time you can switch back to a previous known-good root with
`cps boot rollback`, cancel a pending trial with `cps boot discard-trial`, or
reclaim old unnamed environments with `cps boot prune` (which also runs
automatically before staging).

See [Setup guides](setups/README.md) and
[Boot operations](setups/boot-operations.md).

## Selecting content

CPS gives you several ways to tailor an image without forking packages:

- **Freezes** hold a package at one exact version across upgrades until you
  unfreeze it.
- **Preserved configuration** (`preserve=#true`) keeps your local edits during
  upgrades and stages new vendor defaults for review with `cps config diff`.
- **Mediators** pick which installed package supplies a shared symlink, such as
  `/usr/bin/editor`.
- **Facets** and **variants** filter optional or alternative files inside
  installed packages.

### Facets, separate packages, and variants

Each content-selection problem has one dedicated mechanism:

- A **facet** is optional content inside a single package that never adds
  dependencies — for example headers and `.so` links (`devel`), manual pages
  (`doc.man`), locales (`locale.fr`), debug symbols (`debug.symbols`), or
  32-bit multilib libraries (`isa.i686`). By default, `debug.*` and `isa.*`
  are off and every other facet is on. You can toggle facets globally or for a
  single package.
- A **separate package** is used whenever content must be installed or removed
  independently or introduces its own dependencies (such as a plugin requiring
  another service), even if one build recipe compiles both.
- A **variant** is a mutually exclusive property of the whole image, such as
  `architecture` (built-in) or `container`. Because an image has exactly one
  value for each variant, a package can ship alternative files at the same path
  for different variant values.

Facets and variants only select files inside packages the solver has already
chosen; they never change which packages get installed.

See [Configure an image](client/configuration.md#facets-and-variants-on-an-existing-image)
and [Facets and variants in manifests](maintainer/manifests.md#facets-and-variants).

## Packages and dependencies

Every package version is described by a declarative KDL **manifest** listing
its metadata, dependencies, and **actions** (files, directories, symlinks, hard
links, systemd declarations, and `kernel-install`). CPS has no pre- or
post-install shell scripts; shared derived files such as icon caches, GSettings
schemas, or an initramfs are rebuilt by confined Bubblewrap **triggers** that
run at most once per transaction when watched paths change.

Package names use slash-grouped components like `apps/editor`, and versions
follow `[epoch:]release[-revision]` using dpkg-style ordering (numeric digit
runs, with `~` sorting first). A **package ID** like
`cps://canopa/apps/editor@1.0.0-0` identifies the publisher, name, and exact
version spelling, while CLI **selectors** let you omit the publisher or version
when you don't need them.

Dependencies include `require`, `require-any` (ordered alternatives),
`require-capability` (virtual `cap/` interfaces), `conditional`, `incorporate`,
`exclude`, `recommends`, and `optional`. For ELF executables and shared
libraries, publication automatically generates `cap/elf/ABI/SONAME` capabilities
from the actual binaries so maintainers don't maintain shared-library
dependencies by hand. File payloads are stored and verified by SHA-256 digest
from a **prototype tree** (`DESTDIR`).

See [Write a manifest](maintainer/manifests.md),
[Generated shared-library dependencies](maintainer/manifests.md#generated-shared-library-dependencies),
and [Triggers](maintainer/triggers.md).

## Roles

In a local test setup, one person can do everything. In a real distribution,
CPS separates four roles so a compromise in one place cannot take over the
others:

- **Package maintainers** write manifests and pin build inputs in recipes.
- **Build workers** compile pinned recipes in offline sandboxes and sign build
  attestations.
- **Publishers** review what enters a repository and sign its catalogs.
- **Clients** pin trusted publishers and apply changes to images or running
  machines.

## Publishers, catalogs, and trust

A **repository** holds a publisher's signed catalogs, manifests, and payloads.
Rather than one giant file, a **catalog** is a small signed **catalog root**
pointing by SHA-256 to up to 256 content-addressed **shards**, so publishing a
batch only rewrites the affected shards. Every publication increments a signed
**sequence** number to prevent rollbacks and replays, and plans or locks can
keep referencing a historical **catalog pin** (the root's SHA-256).

Which keys may sign a catalog is defined by the publisher's **trust root**,
which separates offline **root keys** from online **catalog keys** (each with a
threshold and expiry). Key rotation, revocation, and recovery all happen by
signing a new trust root version; clients verify the chain automatically from
their pinned version and reject catalogs signed under older versions. Any
signing key can live on disk or behind an **external signer** backed by an HSM,
PKCS#11 token, or KMS.

Public **mirrors** add a second, independent security layer using **TUF** (The
Update Framework) to guarantee transport integrity and freshness. Clients sync
mirrors into a local **mirror cache** (or an **index-only cache** that fetches
payloads on demand). When multiple publishers are configured, **publisher
order** selects the first publisher offering a new package, while installed
packages stay **sticky** to their original publisher. An optional publisher's
**refresh policy** can allow bounded deferral during a mirror outage.

See [Publish and retire packages](publisher/publishing.md),
[Configure trusted publishers](client/publishers.md),
[Serve a mirror](publisher/mirrors.md), and [Sync mirrors](client/mirrors.md).

## Release profiles and locks

A **release profile** is a named, pre-tested image composition signed by a
primary publisher (optionally pinning companion catalogs) for a fixed
architecture, facet set, and variant set. A profile-following machine protects
that tested base while still allowing compatible local packages, and publishers
can roll composition changes out gradually with **phased rollouts**.

An **image lock** captures one installed image's exact composition — packages,
catalog pins, facets, variants, mediators, and local requests — so you can
reproduce it on another machine. An **image bundle** packages that lock with
all verified repository objects for air-gapped installation.

See [Profiles and image locks](client/profiles.md) and
[Define signed release profiles](publisher/profiles.md).

## Builds

A **build recipe** pins manifest templates, source archives, and a toolchain
catalog by digest, then runs a build script offline inside a Bubblewrap
sandbox. Each template claims its installed files explicitly or via `collect`
patterns, and unwanted files are dropped with `discard`; unclaimed files or
overlapping claims fail the build. One recipe can emit several ordinary
packages, while stripped debug symbols remain in the same package under
`debug.symbols`.

A build produces a **bundle** (effective recipe, expanded manifests, payloads)
and an optional worker-signed in-toto DSSE **attestation** binding every pinned
input to the finished manifests and payloads. Across a tree of recipes,
`cps recipe order`, `cps recipe rebuilds`, and `cps recipe repin` handle build
ordering, soname rebuild planning, and digest updates.

See [Build from pinned sources](maintainer/builds.md),
[Plan builds across recipes](maintainer/orchestration.md), and
[Archive and verify build evidence](publisher/rebuilds.md).
