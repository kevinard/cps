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
  - [1. Prepare the candidate on the signing host](#1-prepare-the-candidate-on-the-signing-host)
  - [2. Transfer the snapshot one-way to the rehearsal host](#2-transfer-the-snapshot-one-way-to-the-rehearsal-host)
  - [3. Rehearse on the self-hosted runner](#3-rehearse-on-the-self-hosted-runner)
  - [4. Promote on the signing host](#4-promote-on-the-signing-host)
- [Rehearsal cases](#rehearsal-cases)
- [Widen a phased rollout](#widen-a-phased-rollout)
  - [Widen manually](#widen-manually)
  - [Advance automatically on a schedule](#advance-automatically-on-a-schedule)
- [Deploy and refresh the mirror](#deploy-and-refresh-the-mirror)
  - [Deploy and retry](#deploy-and-retry)
  - [Schedule daily mirror refreshes](#schedule-daily-mirror-refreshes)
- [Rotate keys in a release process](#rotate-keys-in-a-release-process)

## Build and audit in CI

CI builds and tests CPS inside [the pinned build image](../../ci/Dockerfile)
with no network access during `--frozen` builds and tests. Every pull request
and a daily schedule also run the **Rust dependency audit** check against the
RustSec database, blocking vulnerabilities, unsound crates, and yanked versions.

<details markdown="1">
<summary>CI image pinning and repository hardening checklist</summary>

- The build image pins its Arch base image by digest, verifies dated package
  indexes before installing packages, and checks each Rust archive against its
  committed SHA-256. Locked crates are fetched before entering the offline test
  container (the hosted runner provides only the kernel and Docker engine).
- Protect `main` with required code-owner review and require the **Rust
  dependency audit** check before merge.
- Review changes to dependencies, the CI image and its hashes, and packaging
  recipes before updating pins.

</details>

## Keys on each host

Keep credentials strictly partitioned so no build or rehearsal runner ever
touches a signing key:

| Host | Holds | Never holds |
| --- | --- | --- |
| Offline root key holders | Publisher [root keys](publishing.md#publisher-trust-root) and the mirror's TUF root keys | Anything online |
| Signing host | Publisher catalog keys, the TUF targets, snapshot, and timestamp keys, and the release notes key, each in a file outside the publishing repository and mirror or behind an [external signer](mirrors.md#release-keys-and-external-signers) | Root keys |
| Rehearsal runner | A read-only copy of release objects and publisher trust roots | Signing or deployment credentials |
| GitHub Actions | Nothing secret | Signing keys of any kind |

> **Warning:** Give the rehearsal runner no access to the signing host and no
> write access to its repository, release requests, scripts, or mirror. Keep
> the TUF `targets` key in a hardware token attached only for deployments (daily
> refreshes need only `timestamp` and occasionally `snapshot`). If signing keys
> are ever exposed to a runner that may have run untrusted code, rotate them
> immediately.

## Configure the signing host

Install the reviewed CPS binary and release scripts on the signing host through
a separate administrator process, then set these variables (using **absolute
paths** for every file and directory) in its private service or operator
configuration:

| Variable | Value |
| --- | --- |
| `CPS_BIN` | Installed and reviewed CPS binary |
| `CPS_RELEASE_REPO` | Writable publishing repository |
| `CPS_RELEASE_PUBLISHER` | Publisher name |
| `CPS_RELEASE_SIGNING_KEY` | Catalog keys outside the publishing repository, one per line, exactly the trust root's catalog threshold. Each line is a private key path, `file:PATH`, or `command:DESCRIPTOR` for an external signer |
| `CPS_RELEASE_INPUTS` | Trusted parent directory of release requests |
| `CPS_RELEASE_SOURCE_CACHE` | Optional source cache for release build bundles |
| `CPS_RELEASE_ROLLOUT_GATE` | Administrator-installed cohort health adapter |
| `CPS_RELEASE_ROLLOUT_PLAN` | Approved policy for rollout advancement |
| `CPS_RELEASE_DEPLOY` | Administrator-installed deployment adapter, such as `ci/deploy-mirror.sh` |
| `CPS_RELEASE_DEPLOYED_OUTPUT` | Optional path where `ci/release.sh` writes the deployed catalog SHA-256 |

The bundled deployment adapter (`ci/deploy-mirror.sh`) reads its own mirror
variables; see
[Serving a basic HTTPS mirror](mirrors.md#serving-a-basic-https-mirror).

## Prepare, rehearse, and promote

Every distribution release moves through four steps.

### 1. Prepare the candidate on the signing host

```sh
bash ci/release.sh prepare REQUEST /path/to/new-snapshot
```

This reads `REQUEST/release.kdl`, runs `cps publish release --prepare` so
`repo/current` and the live mirror stay untouched, and writes a private
snapshot directory. Record both the **candidate** and **base** digests printed
by the command.

<details markdown="1">
<summary>What the rehearsal snapshot contains</summary>

The snapshot copies `catalogs`, `catalog-shards`, `manifests`, `blobs`,
`attestations`, and `file-indexes`, plus `candidate` and `base` files.
`build-inputs` and `source-archives` are omitted.

</details>

### 2. Transfer the snapshot one-way to the rehearsal host

Copy the snapshot one-way onto the rehearsal host and expose it read-only under
`CPS_REHEARSAL_REPO`. Place the snapshot, case directories, VM gate adapter,
companion repositories, and public keys inside one absolute directory
`CPS_REHEARSAL_DATA` (the workflow bind-mounts it read-only at the same path
inside the pinned image) and configure:

- `CPS_REHEARSAL_REPO`: read-only snapshot directory
- `CPS_REHEARSAL_CASES`: parent directory of the named rehearsal case directories
- `CPS_REHEARSAL_VM_GATE`: absolute path to the boot and service test adapter
- `CPS_RELEASE_PUBLISHER`: publisher name

### 3. Rehearse on the self-hosted runner

Trigger the **`Release rehearsal`** workflow on the protected `main` branch
with the request name and both recorded digests (leave the base digest empty
for an initial release). It runs package and boot preflight followed by
rehearsal on a self-hosted x86-64 Linux runner labeled `cps-rehearsal` with
Docker installed.

### 4. Promote on the signing host

Once preflight and rehearsal pass for your request, candidate, and base,
authorize promotion on the signing host with the candidate digest from Step 1:

```sh
bash ci/release.sh promote REQUEST REHEARSED_SHA256
```

Promotion rebuilds the catalog from the signing host's reviewed inputs with
`--expect-catalog`, verifies that both the digest and the base still match,
advances `repo/current`, and runs the deployment adapter.

## Rehearsal cases

Each named directory under `CPS_REHEARSAL_CASES` defines one rehearsal case:
a required `image.kdl` (pinned publisher trust roots, target profile, and
architecture), an optional `baselines` file (extra historical catalog digests
to test upgrades from, one per line), and an optional `before-upgrade`
executable.

> **Warning:** Rehearsal cases must cover every release profile signed in the
> candidate catalog. `ci/rehearse-release.sh` fails if any signed profile has
> no matching case.

<details markdown="1">
<summary>Rehearsal runner lifecycle and adapter arguments</summary>

For each case, the runner tests fresh installation plus upgrades from both the
current signed profile and every digest in `baselines`, verifies the applied
catalog pin, and invokes `CPS_REHEARSAL_VM_GATE`:

- If present, `before-upgrade` is invoked with four arguments: the CPS binary,
  baseline root, baseline digest, and candidate digest (useful for installing
  third-party software or staging realistic service state before upgrading).
- `CPS_REHEARSAL_VM_GATE` is invoked with six arguments:
  1. Mode (`fresh` or `upgrade`)
  2. Profile name
  3. Candidate digest
  4. Baseline digest (empty for `fresh`)
  5. Resulting root path
  6. Previous root path (empty for `fresh`)

</details>

## Widen a phased rollout

### Widen manually

On the signing host, advance a
[phased rollout](profiles.md#phased-profile-updates) to a higher percentage
(`1` to `100`) after your health adapter approves:

```sh
bash ci/release.sh widen CURRENT_SHA256 PROFILE PERCENTAGE
```

This raises the signed `rollout-percentage` and advances the catalog sequence
while keeping existing cohort assignments unchanged.

### Advance automatically on a schedule

Write your protected JSON rollout policy at `CPS_RELEASE_ROLLOUT_PLAN` with
`catalog` (the initial promoted digest), `profile` (the profile name), and
`percentages` (at least two strictly increasing steps from `0` to `100`
starting at the signed initial percentage), then schedule
`bash ci/release.sh advance` on the signing host (requires `jq`).

Each scheduled run advances by at most one step. Your `CPS_RELEASE_ROLLOUT_GATE`
health adapter verifies that the mirror serves the requested digest and checks
cohort health; return exit status `75` to defer advancement and wait for more
observations.

## Deploy and refresh the mirror

### Deploy and retry

`ci/release.sh` calls `CPS_RELEASE_DEPLOY` with the repository, publisher, and
exact catalog digest, then records the deployed digest in
`.ci-deployed-catalog`. The bundled adapter runs
[`cps repo deploy`](mirrors.md#serving-a-basic-https-mirror) to export, verify,
write `publisher.json`, and swap `timestamp.json` last.

If mirror deployment fails after local promotion succeeded, retry safely on the
signing host:

```sh
bash ci/release.sh deploy-current CURRENT_SHA256
```

### Schedule daily mirror refreshes

Schedule `bash ci/release.sh refresh-mirror` daily on the signing host
(requires `CPS_MIRROR_DIR` plus `jq`, `stat`, and `timeout`). If the last
signed timestamp still has more than 48 hours left and is unchanged at the
origin, the script exits without writing anything.

Otherwise, it calls the deployment adapter with a fourth argument (`refresh`)
for the deployed catalog. The bundled adapter runs `cps repo refresh`,
re-signing only expiring metadata without touching `targets` or publisher
catalog keys.

> **Note:** As a defense-in-depth boundary, `ci/release.sh` strips
> `CPS_RELEASE_SIGNING_KEY` from the adapter's environment on every deployment
> and refresh.

## Rotate keys in a release process

Keep publisher root keys off the signing host at all times, bringing them out
only to renew, rotate, or revoke trust root keys:

1. Sign the next trust root version using `cps repo trust rotate` or the
   detached `draft` / `sign` / `commit` workflow in
   [Rotate, revoke, and recover keys](publishing.md#rotate-revoke-and-recover-keys).
2. Update `CPS_RELEASE_SIGNING_KEY` on the signing host if catalog keys changed.
3. Publish your next release (or run `cps repo resign` on the current catalog),
   then run `bash ci/release.sh deploy-current` with the new catalog digest.

> **Warning:** Renew your trust root well before its `expires` timestamp.
> Clients reject new current catalogs signed under an expired trust root
> regardless of their mirror refresh policy.

Rotate your mirror's TUF root separately using
[Rotating a mirror's TUF root](mirrors.md#rotating-a-mirrors-tuf-root). To
verify the full split workflow end to end with disposable keys, a 2-of-2
catalog threshold, and test adapters, run `bash tests/release-ci.sh`.
