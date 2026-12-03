# Rehearse and promote releases

[Documentation](../README.md) · [Publishers](README.md)

The scripts in [`ci/`](../../ci) split distribution releases across three
isolated environments: GitHub Actions builds and audits code with zero signing
credentials, a self-hosted rehearsal host tests signed candidate catalogs on
representative images, and a separate signing host signs candidates, promotes
rehearsed digests, widens rollouts, and deploys to the mirror.

## On this page

- [Build and audit in CI](#build-and-audit-in-ci)
- [Keys on each host](#keys-on-each-host)
- [Configure the signing host](#configure-the-signing-host)
- [Prepare, rehearse, and promote](#prepare-rehearse-and-promote)
- [Rehearsal cases](#rehearsal-cases)
- [Widen a phased rollout](#widen-a-phased-rollout)
- [Deploy and refresh the mirror](#deploy-and-refresh-the-mirror)
- [Rotate keys in a release process](#rotate-keys-in-a-release-process)

## Build and audit in CI

CI builds and tests CPS inside [the pinned build image](../../ci/Dockerfile)
(digest-pinned Arch base, verified Rust archives, pre-fetched crates) with no
network access during `--frozen` builds and tests. Every pull request and a
daily schedule also run the **Rust dependency audit** check against RustSec,
blocking vulnerable, unsound, or yanked crates. Protect `main` with required
code-owner review and require that audit check before merge.

## Keys on each host

Keep credentials strictly partitioned so no build or rehearsal runner ever
touches a signing key:

| Host | Holds | Never holds |
| --- | --- | --- |
| Offline root key holders | Publisher [root keys](publishing.md#publisher-trust-root) and TUF root keys | Anything online |
| Signing host | Publisher catalog keys, TUF targets/snapshot/timestamp keys, and release notes key (files outside repo/mirror or [external signers](mirrors.md#release-keys-and-external-signers)) | Root keys |
| Rehearsal runner | Read-only copy of release objects and publisher trust roots | Signing or deployment credentials |
| GitHub Actions | Nothing secret | Signing keys of any kind |

> **Warning:** Give the rehearsal runner no access to the signing host and no
> write access to its repository, release requests, scripts, or mirror. Keep
> the TUF `targets` key in a hardware token attached only for deployments; daily
> refreshes need only `timestamp` (and occasionally `snapshot`). Rotate any key
> exposed to a runner that may have executed untrusted code.

## Configure the signing host

Install the reviewed CPS binary and release scripts on the signing host through
a separate administrator process, then set these variables (using **absolute
paths** for every file and directory):

| Variable | Value |
| --- | --- |
| `CPS_BIN` | Reviewed CPS binary |
| `CPS_RELEASE_REPO` | Writable publishing repository |
| `CPS_RELEASE_PUBLISHER` | Publisher name |
| `CPS_RELEASE_SIGNING_KEY` | Catalog keys outside the repo, one per line, matching the catalog threshold (`PATH`, `file:PATH`, or `command:DESCRIPTOR`) |
| `CPS_RELEASE_INPUTS` | Trusted parent directory of release requests |
| `CPS_RELEASE_SOURCE_CACHE` | Optional source cache for release build bundles |
| `CPS_RELEASE_ROLLOUT_GATE` | Administrator-installed cohort health adapter |
| `CPS_RELEASE_ROLLOUT_PLAN` | Approved JSON policy for scheduled rollout advancement |
| `CPS_RELEASE_DEPLOY` | Administrator-installed deployment adapter (such as `ci/deploy-mirror.sh`) |
| `CPS_RELEASE_DEPLOYED_OUTPUT` | Optional file where `ci/release.sh` writes the deployed catalog SHA-256 |

For `ci/deploy-mirror.sh` mirror variables, see
[Serving a basic HTTPS mirror](mirrors.md#serving-a-basic-https-mirror) and
[cps-repo(1)](../reference/man/cps-repo.1).

## Prepare, rehearse, and promote

1. **Prepare on the signing host:**

   ```sh
   bash ci/release.sh prepare REQUEST /path/to/new-snapshot
   ```

   Runs `cps publish release --prepare` from `REQUEST/release.kdl` (leaving
   `repo/current` and the live mirror untouched) and writes a snapshot containing
   catalogs, shards, manifests, blobs, attestations, file indexes, rebuild
   inputs, archived sources, the publisher's `trust-root.json`, `candidate`,
   and `base`. Record both printed digests.

2. **Transfer the snapshot one-way to the rehearsal host:** Place the snapshot,
   case directories, VM gate adapter, companion repos, and public keys inside
   one absolute directory `CPS_REHEARSAL_DATA` (bind-mounted read-only inside
   the pinned image) and configure `CPS_REHEARSAL_REPO` (snapshot dir),
   `CPS_REHEARSAL_CASES`, `CPS_REHEARSAL_VM_GATE`, and `CPS_RELEASE_PUBLISHER`.

3. **Rehearse on the self-hosted runner:** Trigger the **`Release rehearsal`**
   workflow on `main` with the request name and both digests (leave base empty
   for an initial release). It runs preflight and rehearsal on a self-hosted
   x86-64 Linux runner labeled `cps-rehearsal` with Docker. Profiles with
   trigger handlers need unprivileged user namespaces on that host, so on
   Ubuntu 24.04 and later set `kernel.apparmor_restrict_unprivileged_userns=0`.

4. **Promote on the signing host:** Once preflight and rehearsal pass, promote
   with the recorded candidate digest:

   ```sh
   bash ci/release.sh promote REQUEST REHEARSED_SHA256
   ```

   Promotion rebuilds with `--expect-catalog`, checks that both digest and base
   still match, advances `repo/current`, and runs `CPS_RELEASE_DEPLOY`.

## Rehearsal cases

Each named directory under `CPS_REHEARSAL_CASES` holds a required `image.kdl`
(pinned trust roots, target profile, and architecture), an optional `baselines`
file (extra historical catalog digests, one per line), and an optional
`before-upgrade` executable.

> **Warning:** Rehearsal cases must cover every release profile signed in the
> candidate catalog. `ci/rehearse-release.sh` fails if any signed profile has
> no matching case.

Before any case runs, `cps repo verify` checks that every object the candidate
reaches is in the snapshot with the signed digest, including payloads, rebuild
inputs, and archived sources, and that each archived recipe authenticates
against its attestation.

For each case, the runner tests fresh install plus upgrades from the current
signed profile and every `baselines` digest, invokes `before-upgrade` (args:
CPS binary, baseline root, baseline digest, candidate digest) before upgrading,
and runs `CPS_REHEARSAL_VM_GATE` (args: `fresh`|`upgrade`, profile, candidate
digest, baseline digest, resulting root, previous root).

## Widen a phased rollout

Advance a [phased rollout](profiles.md#phased-profile-updates) manually on the
signing host after your health adapter approves (raises `rollout-percentage`
while keeping cohort assignments unchanged):

```sh
bash ci/release.sh widen CURRENT_SHA256 PROFILE PERCENTAGE
```

For scheduled advancement, write JSON at `CPS_RELEASE_ROLLOUT_PLAN` with
`catalog` (initial promoted digest), `profile`, and `percentages` (at least two
strictly increasing steps from `0` to `100` starting at the initial percentage),
then schedule `bash ci/release.sh advance` (requires `jq`). Each run advances at
most one step; `CPS_RELEASE_ROLLOUT_GATE` returns exit status `75` to defer and
wait for more observations.

## Deploy and refresh the mirror

`ci/release.sh` invokes `CPS_RELEASE_DEPLOY` with the repository, publisher, and
exact catalog digest, recording the deployed digest in `.ci-deployed-catalog`.
The bundled adapter runs [`cps repo deploy`](mirrors.md#serving-a-basic-https-mirror).
If deployment fails after promotion, retry safely with:

```sh
bash ci/release.sh deploy-current CURRENT_SHA256
```

Schedule `bash ci/release.sh refresh-mirror` daily on the signing host (requires
`CPS_MIRROR_DIR`, `jq`, `stat`, `timeout`). It exits without writing if more
than 48 hours remain on an unchanged origin timestamp; otherwise it invokes the
adapter with `refresh`, running `cps repo refresh` without touching `targets` or
catalog keys. As defense in depth, `ci/release.sh` strips
`CPS_RELEASE_SIGNING_KEY` from the adapter's environment on every deployment and
refresh.

## Rotate keys in a release process

Keep publisher root keys off the signing host at all times:

1. Sign the next trust root version via `cps repo trust rotate` or `draft` /
   `sign` / `commit` ([Rotate, revoke, and recover keys](publishing.md#rotate-revoke-and-recover-keys)).
2. Update `CPS_RELEASE_SIGNING_KEY` on the signing host if catalog keys changed.
3. Publish the next release (or run `cps repo resign`), then run
   `bash ci/release.sh deploy-current` with the new catalog digest.

> **Warning:** Renew your trust root well before its `expires` timestamp—clients
> reject new current catalogs signed under an expired trust root regardless of
> mirror refresh policy.

Rotate your mirror's TUF root separately via
[Rotating a mirror's TUF root](mirrors.md#rotating-a-mirrors-tuf-root). Exercise
the full split workflow locally with `bash tests/release-ci.sh`.
