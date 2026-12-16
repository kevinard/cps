# Concepts and vocabulary

[Documentation](README.md) · [Quickstart](quickstart.md) ·
[CLI reference](reference/README.md)

CPS pairs an illumos IPS-inspired package model with signed catalogs, Btrfs boot
environments, and reproducible builds. The first half covers concepts every user
encounters; the second covers packaging, builds, and repository trust.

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

An **image** is a Linux root filesystem paired with its package database under
`/usr/lib/sysimage/cps`. Keeping the database inside the root ensures any Btrfs
snapshot carries the exact package state matching its files. Packages never ship
files under `/var`; every image starts with an empty `/var` mount point that
`tmpfiles.d` and `sysusers.d` populate at boot.

Every change — live on `/` or offline with `--root` — runs as a recoverable
**transaction**. CPS plans the change against pinned signed catalogs, fetches
and verifies payloads, writes a recovery journal, updates files in dependency
order, runs sandboxed triggers and systemd actions, and commits the new
revision. If a transaction stops partway through, `cps status` shows where it
paused so you can run `cps resume` or `cps abort`. You can also save a plan for
later review with `--save-plan`, and check managed files offline at any time
with `cps verify`.

Packages you ask for yourself are recorded as **explicit**; dependencies pulled
in automatically can be cleaned up with `cps autoremove`.

See [Manage a running system](client/system.md) and
[Manage an inactive image](client/images.md).

## Boot environments

On a Btrfs host, a **boot environment** pairs a root subvolume with its kernel,
initramfs (or signed Unified Kernel Image), and boot entry on the EFI System
Partition. All environments share one `/var` subvolume so logs, databases, and
caches survive upgrades and rollbacks.

Ordinary updates apply live after CPS saves a **backup** snapshot. Updates that
touch the kernel, initramfs, or core runtime **stage** into a fresh writable
snapshot and boot first as a **trial** with a bounded number of attempts. Before
reboot, CPS merges any `/etc` edits made since staging into the trial. Once the
trial passes its boot health check, it is **blessed** as **known good**; if it
fails, the bootloader falls back to the previous known-good root automatically.

Switch back anytime with `cps boot rollback`, cancel a pending trial with
`cps boot discard-trial`, or clean up old environments with `cps boot prune`.

See [Setup guides](setups/README.md) and
[Boot operations](setups/boot-operations.md).

## Selecting content

CPS lets you tailor an image without forking packages:

- **Freezes** hold a package at one exact version across upgrades.
- **Preserved configuration** (`preserve=#true`) keeps your local `/etc` edits
  and stages new vendor defaults for review with `cps config diff`.
- **Mediators** pick which installed package provides a shared symlink, such as
  `/usr/bin/editor`.
- **Facets** and **variants** filter optional or alternative files inside
  installed packages.

### Facets, separate packages, and variants

Each content-selection problem has one mechanism:

- A **facet** controls optional files inside a package that never add
  dependencies — such as headers (`devel`), man pages (`doc.man`), locales
  (`locale.fr`), debug symbols (`debug.symbols`), or 32-bit multilib libraries
  (`isa.i686`). By default, `debug.*` and `isa.*` are off and all others are on.
- A **separate package** is used whenever content needs independent installation
  or its own dependencies, even if one build recipe compiles both.
- A **variant** is a mutually exclusive image property (such as `architecture`
  or `container`) letting a package ship alternative files at the same path.

Facets and variants only filter files inside already-selected packages; they
never change which packages are installed.

See [Configure an image](client/configuration.md#facets-and-variants-on-an-existing-image)
and [Facets and variants in manifests](maintainer/manifests.md#facets-and-variants).

## Packages and dependencies

Every package version has a declarative KDL **manifest** listing metadata,
dependencies, and actions (files, directories, links, systemd declarations, and
`kernel-install`). CPS has no install shell scripts; derived caches such as icon
caches or initramfs images are rebuilt by confined Bubblewrap **triggers** that
run at most once per transaction.

Package names use slash-grouped components like `apps/editor`, and versions use
dpkg-style `[epoch:]release[-revision]` ordering. A **package ID**
(`cps://canopa/apps/editor@1.0.0-0`) names the exact publisher, package, and
version spelling, while CLI selectors let you omit the publisher or version.

Dependencies support required packages, ordered alternatives (`require-any`),
virtual capabilities (`require-capability`), conditionals, version pins
(`incorporate`), exclusions, and optional/recommended add-ons. Publication
derives ELF shared-library capabilities automatically from binaries and verifies
file payloads by SHA-256 digest from a **prototype tree** (`DESTDIR`).

See [Write a manifest](maintainer/manifests.md) and
[Triggers](maintainer/triggers.md).

## Roles

In a local test, one person can do everything. In a distribution, CPS separates
four roles so a compromise in one place cannot take over the others:

- **Package maintainers** write manifests and pin build inputs in recipes.
- **Build workers** compile pinned recipes in offline sandboxes and sign
  attestations.
- **Publishers** review what enters a repository and sign its catalogs.
- **Clients** pin trusted publishers and apply changes to images or hosts.

## Publishers, catalogs, and trust

A **repository** stores a publisher's signed catalogs, manifests, and payloads.
Each **catalog** is a signed **catalog root** referencing content-addressed
**shards** with a monotonically increasing **sequence** number to prevent
rollbacks and replays. Plans and locks can pin a specific catalog root by
SHA-256 (**catalog pin**).

A publisher's **trust root** separates offline **root keys** from online
**catalog keys** (each with a threshold and expiry) so key rotation and
revocation chain automatically from the client's pinned trust root. Any key can
live on disk or behind an **external signer** (HSM, PKCS#11, or KMS).

Public **mirrors** add a second security layer using **TUF** for transport
integrity and freshness. Clients sync mirrors locally (or index-only, fetching
payloads on demand). **Publisher order** picks which publisher supplies a new
package, while installed packages stay **sticky** to their publisher.

A publisher can keep several **release tracks**, such as `rolling` and a
supported release `2027`. Each track is its own repository and catalog
lineage under the same publisher and trust root, and every catalog names its
track. A client follows one track per publisher and accepts only that track's
catalogs; moving to another track is an explicit step, and the next upgrade
moves installed packages to it. A new track starts as a copy of a published
catalog, so its packages keep their package IDs and are not rebuilt.

See [Publish and retire packages](publisher/publishing.md),
[Release tracks](publisher/tracks.md),
[Configure trusted publishers](client/publishers.md),
[Serve a mirror](publisher/mirrors.md), and [Sync mirrors](client/mirrors.md).

## Release profiles and locks

A **release profile** is a named, pre-tested image composition signed by a
primary publisher for a fixed architecture, facet set, and variant set.
Profile-following hosts keep that base intact while allowing compatible local
packages, and publishers can roll updates out gradually via **phased rollouts**.

An **image lock** captures one image's exact composition (packages, catalog
pins, facets, variants, mediators, and local requests) for reproduction
elsewhere; an **image bundle** pairs that lock with verified objects for
air-gapped installs.

See [Profiles and image locks](client/profiles.md) and
[Define signed release profiles](publisher/profiles.md).

## Builds

A **build recipe** pins manifest templates, source archives, and a toolchain
catalog by digest, then runs offline inside a Bubblewrap sandbox. Every staged
file must be explicitly claimed by a manifest or dropped with `discard`. One
recipe can emit multiple packages, while stripped debug symbols stay in the same
package under `debug.symbols`.

Builds output a **bundle** (effective recipe, expanded manifests, payloads) and
an optional worker-signed in-toto DSSE **attestation** binding inputs to
outputs. Single-run signed builds can publish immediately and be verified
reproducible asynchronously in the catalog's reproducibility registry, or proved
synchronously with `--check-reproducible`.

See [Build from pinned sources](maintainer/builds.md),
[Plan builds across recipes](maintainer/orchestration.md), and
[Archive and verify build evidence](publisher/rebuilds.md).
