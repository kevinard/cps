# Define and validate signed release profiles

[Documentation](../README.md) · [Publishers](README.md)

A [release profile](../concepts.md#release-profiles-and-locks) is a named image
composition that CPS resolves, checks, and signs into your catalog before
publishing. Images following a profile get that exact package set while still
being able to install compatible local packages.

## On this page

- [Checking release composition](#checking-release-composition)
  - [What CPS checks at publication time](#what-cps-checks-at-publication-time)
  - [What the signed profile records](#what-the-signed-profile-records)
- [Checking upgrades from deployed releases](#checking-upgrades-from-deployed-releases)
  - [Check additional historical baselines](#check-additional-historical-baselines)
  - [How CPS replays each upgrade](#how-cps-replays-each-upgrade)
  - [Stage before promoting](#stage-before-promoting)
- [Checking shared libraries](#checking-shared-libraries)
  - [What `elf-check` verifies](#what-elf-check-verifies)
  - [Require explicit dependency declarations](#require-explicit-dependency-declarations)
- [Companion publishers](#companion-publishers)
  - [Resolution and baseline pins](#resolution-and-baseline-pins)
  - [Companion lineage across updates](#companion-lineage-across-updates)
  - [Require build provenance for companions](#require-build-provenance-for-companions)
- [Phased profile updates](#phased-profile-updates)
  - [How cohorts are assigned](#how-cohorts-are-assigned)
  - [Widen a rollout](#widen-a-rollout)
  - [Override a rollout gate on an image](#override-a-rollout-gate-on-an-image)
- [Security advisories](#security-advisories)
  - [Validation and lifecycle rules](#validation-and-lifecycle-rules)

## Checking release composition

Add one or more `profile` blocks inside the `publisher` block of
[`publish-policy.kdl`](publishing.md#publishing-policy) to gate every catalog
update on a clean image solve:

```kdl
profile "desktop" architecture="x86_64" {
    package "desktop/base"
    package "system/kernel@7.2.11-0"
    facet "doc.man" #false
    facet "locale.*" #false
    variant "container" #false
    allow-facet-override "devel"
}
```

> **Warning:** Once a catalog passes profile checks, CPS signs that requirement
> into the catalog. Every later publication and withdrawal needs a policy with
> at least one profile, so batch coordinated package updates into one release
> whenever individual changes would break a profile.

### What CPS checks at publication time

Before signing a candidate catalog, CPS runs the image solver against each
profile using its architecture, facet rules, and variants. It verifies
dependencies, file ownership, and kernel action consistency.

<details markdown="1">
<summary>Root selection, facets, variants, and overrides</summary>

- Unversioned profile packages select their newest active version from the
  release's publisher; dependencies may pick any compatible active version.
- Facet rules accept exact names and trailing wildcards using the same
  precedence and built-in `debug.*` and `isa.*` defaults as images. Facets and
  variants filter files inside resolved packages and never change the resolved
  package set.
- `allow-facet-override PATTERN` lets images add per-package facet rules for
  matching facets (like `devel` or `doc.*`) on profile-protected packages.
  Without it, images can only override facets on locally installed packages.
  See [facet rules on profile images](../client/profiles.md#facet-rules-on-profile-images).

</details>

### What the signed profile records

Each signed profile records the exact versions of the requested root packages,
the manifest digest of every package in the resolved composition, and the
checked architecture, facets, variants, and allowed facet overrides (stored in
the primary catalog).

A profile keeps its image configuration across releases. If you need a different
architecture, facet set, or variant setup, declare a new profile name instead of
changing an existing one.

## Checking upgrades from deployed releases

Once a profile has a signed composition, CPS automatically simulates an upgrade
from the current release before publishing the next one.

### Check additional historical baselines

To keep checking upgrades from older releases still running in your fleet, pin
them on the `profile` block:

- Add `upgrade-from-sha256="<signed catalog SHA-256>"` on the `profile` node to
  check one extra historical release (or supply a baseline before the first
  composition is signed).
- Add one `upgrade-from "<catalog SHA-256>"` child per historical composition
  inside the `profile` block to check several deployed releases. Each child
  requires a signed composition for that profile and replays its recorded
  companion pins. CPS still checks the current release as well.

### How CPS replays each upgrade

CPS reconstructs each baseline's managed package state, runs the update planner
toward the candidate, and verifies that directory and kernel transitions succeed
with only packages available in the candidate.

These publication-time checks model a clean image's managed state. Verify live
service behavior and boot health during staging and boot rehearsal.

<details markdown="1">
<summary>Baseline reconstruction details</summary>

1. If the baseline catalog already has the same named profile, CPS replays its
   recorded composition and companion pins (architecture, facets, variants, and
   publisher order must match), and the candidate's signed package set supplies
   exact update constraints.
2. If the baseline has no signed profile under that name, CPS selects the newest
   baseline versions of the current profile's root names, runs the ordinary
   solver, and verifies that it reaches the candidate's root versions.

</details>

### Stage before promoting

Stage a candidate with `publish release --prepare` to keep the production
pointer on the previous release while you copy the candidate digest into a
private repository and run upgrade and boot checks. Once it passes, rerun
publication with `--expect-catalog SHA256`.

CPS advances the pointer only if the release base is still current and the
recomputed catalog matches the tested digest. The
[release process](release-process.md) automates this flow end to end.

## Checking shared libraries

For native `x86_64` or `aarch64` profiles, add an `elf-check` block with 1 to 32
ordered default `library-dir` entries to check dynamic library links before
publishing:

```kdl
profile "desktop" architecture="x86_64" {
    package "desktop/base"
    elf-check {
        library-dir "/usr/lib"
        library-dir "/lib64"
    }
}
```

`elf-check` supports only `x86_64` and `aarch64`. To exercise the gate locally
with a compiled executable, shared library, and stripped section headers
(`objcopy --strip-section-headers`), run
[`tests/elf-profile.sh`](../../tests/elf-profile.sh).

### What `elf-check` verifies

CPS hashes the selected payloads, reads ELF program headers as data, and checks
both the fresh composition and the result of every simulated upgrade.

<details markdown="1">
<summary>What is checked and what is out of scope</summary>

| Checked | Out of scope |
| --- | --- |
| `PT_INTERP` and `DT_NEEDED` resolved against the signed file map (including symlinks, hard links, and pinned companion packages) | Symbol-by-symbol relocation |
| Per-object `DT_RUNPATH` / `DT_RPATH` (up to 64 directories), supporting absolute paths and `$ORIGIN` / `${ORIGIN}` | Libraries loaded dynamically with `dlopen` |
| File availability, ELF class, and machine compatibility | Inherited search paths |
| Non-weak GNU version nodes required by each direct dependency (checked by name and hash via dynamic-segment pointers, even when section headers are stripped) | Loader state from the running system |

</details>

### Require explicit dependency declarations

Set `require-declarations=#true` on `elf-check` so every external package
providing an ELF interpreter or shared library must be declared in the manifest.
Interpreters need a direct `require`; shared libraries need either a direct
`require` or a
[generated capability requirement](../maintainer/manifests.md#generated-shared-library-dependencies)
satisfied by the provider in the signed composition.

Generated capabilities let the solver skip providers that dropped a needed
soname or version node, while `elf-check` still verifies your ordered library
directories, interpreters, and facet-filtered files.

> **Warning:** Once enabled, the signed profile records its library directories,
> version-checking requirement, and `require-declarations` gate. Later catalogs
> must keep those checks for that profile.

## Companion publishers

When a profile pulls packages from another repository, declare each companion
publisher inside the `profile` block:

```kdl
profile "cps-runtime" architecture="x86_64" {
    package "system/cps"
    package "system/canopa-trust"
    package "system/git-build"
    publisher "canopa-runtime-seed" catalog-sha256="<signed seed catalog SHA-256>" {
        repository "../runtime-seed"
        trust-root "../runtime-seed.trust.json"
    }
}
```

### Resolution and baseline pins

Paths resolve relative to the directory holding `publish-policy.kdl`. CPS
verifies each pinned companion catalog against its trust root, then resolves
packages from the release publisher first and companions in declaration order.
During upgrade checks, installed packages keep their original publishers.

<details markdown="1">
<summary>Pinning a different companion baseline during upgrades</summary>

- If the baseline catalog has no signed record for the profile, you can set
  `upgrade-from-sha256` on the companion publisher (the `profile` itself must
  also set `upgrade-from-sha256`).
- If the baseline already has a signed profile record, any companion
  `upgrade-from-sha256` must match its signed pin.
- Without a baseline profile record or companion override, CPS falls back to the
  candidate's `catalog-sha256` pin.

</details>

### Companion lineage across updates

The primary catalog signs the ordered companion catalog digests, each
companion's catalog sequence, and the SHA-256 of its version 1 trust root so
images can verify the companion even across key rotations. Saved plans keep
using their original catalog set.

> **Warning:** Before advancing a profile's companion pin, keep the previous
> companion catalog object in your publishing machine's companion repository or
> cache. CPS verifies that the new companion catalog advances the sequence and
> preserves known package identities, withdrawals, attestations, and trust root
> history. Primary mirror sync rejects successors that drop recorded companion
> lineage, replace the version 1 trust root, or reuse a sequence number with a
> different digest.

### Require build provenance for companions

Add a `build-trust` block inside a companion publisher to require version 1
build provenance for companion packages in the fresh composition and every
checked upgrade (including packages carried over from the baseline):

```kdl
build-trust minimum-builders=2 {
    builder-key "../keys/worker-a.der"
    builder-key "../keys/worker-b.der"
}
```

> **Warning:** Companion builder keys must be separate from every key in both
> the primary and companion publishers' trust root histories.

The primary catalog signs the companion's builder keys and threshold alongside
its catalog pin. Later catalogs may rotate those builder keys, but they must
keep a builder policy for that guarded companion.

<details markdown="1">
<summary>How images enforce and audit companion build provenance</summary>

- Images following the profile enforce the signed policy on all companion
  packages selected by an install or update, including unchanged packages and
  packages outside the tested composition.
- For unchanged packages, CPS reuses archived evidence that satisfies the signed
  policy or checks the attestation in the pinned catalog. New and changed
  packages must also satisfy any local image policy configured for that
  publisher.
- Applying a guarded plan archives the primary catalog that signed the companion
  policy, so you can audit installed packages offline with
  `cps publisher audit-builds --root image seed` against both the signed policy
  and any local companion policy.

</details>

## Phased profile updates

Throttle how fast a fleet adopts a composition-changing upgrade by adding
`rollout-percentage` to a profile in `publish-policy.kdl`:

```kdl
profile "desktop" architecture="x86_64" rollout-percentage=10 {
    package "desktop/base@2.0.0-0"
}
```

| `rollout-percentage` | Effect on fleet upgrades |
| --- | --- |
| `0` | Pauses composition-changing upgrades for all cohorts |
| `1`–`99` | Releases the upgrade only to images whose cohort is below the percentage; all others defer the entire composition change (including pinned companion packages) |
| `100` or omitted | Makes the profile available to every cohort |

New images can always install a profile regardless of percentage, and mirror
refreshes keep running while a package upgrade is deferred.

### How cohorts are assigned

CPS deterministically maps each image to a cohort from `0` to `99` using the
image's original identity plus the target profile's roots, manifest digests, and
companion catalog pins. Independently created images get separate identities,
boot environments inherit their source image's cohort for the same target, and
cloned images share a cohort.

### Widen a rollout

Keep the exact same composition, roots, and companion pins, then either raise
`rollout-percentage` in `publish-policy.kdl` and publish with
`refresh-profiles=#true` against the current catalog, or run
`cps repo widen-rollout` directly on the current catalog. Existing cohort
assignments stay intact.

If an earlier composition is still deployed in the fleet, keep
`upgrade-from-sha256` in your policy so CPS continues checking upgrades from it.
The [release process](release-process.md#widen-a-phased-rollout) can widen a
rollout automatically in approved steps after a cohort health check.

### Override a rollout gate on an image

A deferred `cps upgrade` explains why it paused and saves no plan. To apply a
deferred release early on a specific host, pass `--force-rollout`:

```sh
sudo cps upgrade --force-rollout
cps upgrade --root image --force-rollout -n --save-plan upgrade.json
```

CPS logs the override in the saved plan and transaction history while keeping
every signature, dependency, and image check active.

## Security advisories

Attach security advisories right inside the profile that ships the fix:

```kdl
advisory "CPS-2026-01" package="library/runtime" affected="<2.0.0-0" summary="Runtime security fix" action="Restart dependent applications"
```

At publication time, CPS verifies that `package` is in the resolved composition
and that its version is outside the `affected` range. Clients see matching
advisories in `cps upgrade --check`, even while a rollout is deferred, along
with the fixed version and any operator `action`.

### Validation and lifecycle rules

<details markdown="1">
<summary>Field limits, carry-forward, and revision rules</summary>

- `id` must be 1 to 64 bytes of `[A-Za-z0-9._-]`.
- `affected`, `summary`, and the optional `action` must each be a single line of
  at most 256 bytes.
- Later releases carry the advisory forward automatically as long as the profile
  still includes the package from the same publisher, and publication rejects
  any new profile version matching the `affected` range.
- To update an advisory's notice, redeclare it with the same `id` and `package`.

</details>
