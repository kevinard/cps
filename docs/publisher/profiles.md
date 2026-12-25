# Define and validate signed release profiles

[Documentation](../README.md) · [Publishers](README.md)

A [release profile](../concepts.md#release-profiles-and-locks) is a named image
composition that CPS resolves, checks, and signs into your catalog before
publishing. Images following a profile receive that exact package set while
still allowing compatible local packages.

## On this page

- [Checking release composition](#checking-release-composition)
- [Checking upgrades from deployed releases](#checking-upgrades-from-deployed-releases)
- [Checking shared libraries](#checking-shared-libraries)
- [Companion publishers](#companion-publishers)
- [Phased profile updates](#phased-profile-updates)
- [Security advisories](#security-advisories)
  - [Verify a CSAF export offline](#verify-a-csaf-export-offline)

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
    allow-facet-override "devel"
}
```

> **Warning:** Once a catalog passes profile checks, CPS signs that requirement
> into the catalog. Every later publication and withdrawal needs a policy with
> at least one profile, so batch coordinated package updates into one release
> whenever individual changes would break a profile.

Before signing a candidate catalog, CPS solves each profile for its
architecture and facets, verifying dependencies, file ownership, and
kernel actions. Unversioned profile packages pick the newest active version from
the release publisher; facets filter files inside resolved packages
without changing the package set; `allow-facet-override` lets images override
matching facets on profile-protected packages
([facet rules on profile images](../client/profiles.md#facet-rules-on-profile-images)).

Each signed profile records the resolved root versions, every package's manifest
digest, and the profile's architecture, facets, and allowed overrides.
A profile keeps its image configuration across releases—declare a new profile
name instead of changing an existing one's architecture or facets.

## Checking upgrades from deployed releases

Once a profile has a signed composition, CPS automatically simulates an upgrade
from the current release before publishing the next one, verifying that managed
package, directory, and kernel transitions succeed using only candidate
packages. (These checks model managed state; verify live boot and service health
during staging and rehearsal.)

To keep checking upgrades from older deployed releases still running in your
fleet, pin them on the `profile` block:

- Set `upgrade-from-sha256="<signed catalog SHA-256>"` on the `profile` node to
  check one extra historical release (or supply a baseline before the first
  composition is signed).
- Add one or more `upgrade-from "<catalog SHA-256>"` children inside the
  `profile` block to check multiple historical signed compositions (replaying
  each baseline's recorded companion pins).

To test a candidate before advancing `repo/current`, stage it with
`cps publish release --prepare`, run upgrade and boot checks against the staged
digest, and promote with `--expect-catalog SHA256`. See
[Releases](https://github.com/kevinard/canopa-tools/blob/main/docs/releases.md) in canopa-tools for scripts that do this from
separate hosts.

## Checking shared libraries

For native `x86_64` or `aarch64` profiles, add an `elf-check` block (1 to 32
ordered `library-dir` entries) to verify dynamic links across both fresh
compositions and every simulated upgrade:

```kdl
profile "desktop" architecture="x86_64" {
    package "desktop/base"
    elf-check require-declarations=#true {
        library-dir "/usr/lib"
        library-dir "/lib64"
    }
}
```

CPS inspects ELF program headers as data and checks `PT_INTERP`, `DT_NEEDED`,
per-object `DT_RUNPATH`/`DT_RPATH` (including `$ORIGIN`), ELF class/machine
compatibility, and non-weak GNU version nodes (even when section headers are
stripped). Symbol-by-symbol relocation, `dlopen`, and running-host loader state
are out of scope. Test locally with
[`tests/elf-profile.sh`](../../tests/elf-profile.sh).

With `require-declarations=#true`, every external package providing an
interpreter must be listed as a direct `require`, and every shared-library
provider must be satisfied by a direct `require` or a
[generated capability requirement](../maintainer/manifests.md#generated-shared-library-dependencies).

> **Warning:** Once enabled, the signed profile records its `elf-check` library
> directories, version checks, and `require-declarations` gate. Later catalogs
> must keep those checks for that profile.

## Companion publishers

When a profile pulls packages from another repository, declare each companion
inside the `profile` block (paths resolve relative to `publish-policy.kdl`):

```kdl
profile "cps-runtime" architecture="x86_64" {
    package "system/cps"
    package "system/canopa-trust"
    publisher "canopa-runtime-seed" catalog-sha256="<signed seed catalog SHA-256>" {
        repository "../runtime-seed"
        trust-root "../runtime-seed.trust.json"
        build-trust minimum-builders=2 {
            builder-key "../keys/worker-a.der"
            builder-key "../keys/worker-b.der"
        }
    }
}
```

CPS verifies each pinned companion catalog against its trust root and resolves
packages from the release publisher first, then companions in declaration order
(during upgrades, installed packages stay with their original publishers). When
upgrading from a baseline without a signed profile, you can set
`upgrade-from-sha256` on the companion alongside the profile's
`upgrade-from-sha256`.

> **Warning:** Before advancing a profile's companion pin, keep the previous
> companion catalog object in your publishing machine's companion repository or
> cache. CPS checks companion sequence continuity, package identity,
> withdrawals, attestations, and trust root history; primary mirror sync rejects
> successors that break companion lineage.

Adding `build-trust` inside a companion publisher signs those builder keys,
threshold, and optional `require-reproducible=#true` gate into the primary
catalog and enforces version 1 build provenance on companion packages both at
publication time and on following images (offline audits via
`cps publisher audit-builds`). Later catalogs may rotate those keys but must
keep a builder policy for that companion.

> **Warning:** Companion builder keys must be separate from every key in both
> the primary and companion publishers' trust root histories.

## Phased profile updates

Throttle fleet adoption of a composition-changing upgrade by setting
`rollout-percentage` on a profile in `publish-policy.kdl`:

```kdl
profile "desktop" architecture="x86_64" rollout-percentage=10 {
    package "desktop/base@2.0.0-0"
}
```

| `rollout-percentage` | Effect on fleet upgrades |
| --- | --- |
| `0` | Pauses composition-changing upgrades for all cohorts |
| `1`–`99` | Releases the upgrade only to images whose cohort is below the percentage; all others defer the entire composition change (including pinned companions) |
| `100` or omitted | Releases the profile to every cohort |

New images always install the profile regardless of percentage, and mirror
refreshes continue normally while an upgrade is deferred.

CPS deterministically maps each image to a cohort from `0` to `99` using the
image's original identity plus the target profile's roots, manifest digests, and
companion pins (boot environments inherit their source image's cohort; cloned
images share a cohort).

To **widen a rollout** without changing cohorts, keep the exact same
composition, roots, and companion pins, then either raise `rollout-percentage`
in `publish-policy.kdl` and publish with `refresh-profiles=#true`, or run
`cps repo widen-rollout` on the current catalog. Clients report the same
[release identity](../client/profiles.md#compare-a-release-with-an-approved-composition)
for every widened publication. Keep `upgrade-from-sha256` for
any earlier composition still deployed in the fleet. See
[Widen a phased rollout](https://github.com/kevinard/canopa-tools/blob/main/docs/releases.md#widen-a-phased-rollout) in canopa-tools
to automate stepped widening.

To **override a rollout gate** on a specific host early, pass `--force-rollout`
to `cps upgrade` (all signature, dependency, and image checks remain active):

```sh
sudo cps upgrade --force-rollout
cps upgrade --root image --force-rollout -n --save-plan upgrade.json
```

## Security advisories

Attach security advisories (including VEX statements) inside the profile:

```kdl
advisory "CPS-2026-01" package="library/runtime" affected="<2.0.0-0" \
    cve="CVE-2026-12345" severity="high" \
    cvss="CVSS:3.1/AV:N/AC:L/PR:N/UI:N/S:U/C:H/I:H/A:H" \
    published="2026-12-15T00:00:00Z" \
    summary="Runtime security fix" action="Restart dependent applications"

advisory "CPS-2026-02" package="library/runtime" status="not_affected" \
    cve="CVE-2026-99999" justification="vulnerable_code_not_present" \
    summary="Affected optional module is disabled in this build"
```

At publication time, CPS verifies that `package` is in the resolved composition
and, for `status="fixed"` (the default), outside the `affected` range (`id` is
1–64 bytes of `[A-Za-z0-9._-]`; `affected`, `summary`, and optional `action`
are single lines up to 256 bytes; `cve` accepts a comma-separated list of up to
32 external IDs; `severity` is `low`, `medium`, `high`, or `critical`;
`status` is `fixed`, `not_affected`, or `under_investigation`; `justification`
uses standard CSAF/OpenVEX labels and is allowed only with `not_affected`).

Clients see matching `fixed` advisories in `cps upgrade --check`, even while a
rollout is deferred, and `advisories-only` unattended upgrades gate solely on
matching `fixed` advisories (never `not_affected` or `under_investigation` VEX
notices). Later releases carry `fixed` advisories forward automatically (and
reject versions matching `affected`); `not_affected` and `under_investigation`
statements carry forward only while the package build is unchanged unless
restated in `publish-policy.kdl`. Redeclare with the same `id` and `package` to
revise a notice.

To export a profile's signed advisories as a CSAF 2.0 VEX JSON document (pass
`--companion REPO:TRUST_ROOT` for any companion publishers in the profile):

```sh
cps repo csaf --repo repo --trust-root canopa.trust.json --profile server
```

### Verify a CSAF export offline

A CSAF export carries no signature of its own. Instead it is reproducible:
the same signed catalog, profile, companion catalogs, date, and CPS version
always produce the same bytes. A recipient checks an export by regenerating
it from verified inputs and comparing. The export names those inputs:

| Input | Where the export records it |
| --- | --- |
| Signed catalog SHA-256 | `document.tracking.revision_history[0].summary` |
| Publisher, track, profile, architecture | `document.publisher.name`, `document.notes[0].text` |
| Date | `document.tracking.current_release_date` |
| CPS version | `document.tracking.generator.engine.version` |
| Companion catalogs | Pinned inside the signed profile |

The recipient needs the publisher's trust root obtained out of band, a copy
of the repository that still holds that catalog (a publisher repository or a
synced client cache such as `/var/lib/cps/canopa`), a repository and trust
root for each companion publisher, and the same CPS version. Name the
profile you expect, not the one the export claims:

```sh
catalog=$(jq -r '.document.tracking.revision_history[0].summary | split(" ")[2]' export.json)
date=$(jq -r .document.tracking.current_release_date export.json)
SOURCE_DATE_EPOCH=$(date -d "$date" +%s) cps repo csaf --repo repo \
    --trust-root canopa.trust.json --profile server --catalog "$catalog" \
    -o regenerated.json
cmp export.json regenerated.json
```

`cps repo csaf` verifies the catalog against the pinned trust root and each
companion catalog against its pin, so a match proves the export is exactly
what that signed profile says. `cmp` fails on any changed byte and on an
export from another profile, catalog, or companion set. Compare the file as
CPS wrote it: reformatting the JSON also fails. To send exports where no
repository copy is available, sign the exported file with your own tooling.
