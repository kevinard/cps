# Publish and retire packages

[Documentation](../README.md) · [Publishers](README.md)

Every CPS repository starts with a signed trust root and grows one signed catalog
at a time. Use `cps publish manifests` for quick local repositories, or switch
to `cps publish bundle` and `cps publish release` when you want signed build
evidence enforced before anything enters the catalog.

## On this page

- [Keys and where they live](#keys-and-where-they-live)
- [Create the trust root](#create-the-trust-root)
  - [A single-key repository](#a-single-key-repository)
  - [A threshold trust root](#a-threshold-trust-root)
- [Publish packages](#publish-packages)
  - [Build and publish a kernel livepatch](#build-and-publish-a-kernel-livepatch)
  - [Publish many packages in one catalog](#publish-many-packages-in-one-catalog)
  - [Enable catalog file indexes](#enable-catalog-file-indexes)
  - [Sign with several catalog keys or an external signer](#sign-with-several-catalog-keys-or-an-external-signer)
- [Publishing policy](#publishing-policy)
  - [Verify toolchains offline](#verify-toolchains-offline)
  - [Require multiple independent builders](#require-multiple-independent-builders)
- [Publish a coordinated release](#publish-a-coordinated-release)
- [Publisher trust root](#publisher-trust-root)
  - [Expiry](#expiry)
- [Rotate, revoke, and recover keys](#rotate-revoke-and-recover-keys)
  - [Rotate or revoke keys in one step](#rotate-or-revoke-keys-in-one-step)
  - [Sign with offline root keys](#sign-with-offline-root-keys)
  - [Re-sign the current catalog](#re-sign-the-current-catalog)
  - [Recover from a compromised catalog key](#recover-from-a-compromised-catalog-key)
  - [Recover from a compromised or lost root key](#recover-from-a-compromised-or-lost-root-key)
- [Withdrawing and obsoleting packages](#withdrawing-and-obsoleting-packages)
  - [Withdraw a single version](#withdraw-a-single-version)
  - [Obsolete a package name](#obsolete-a-package-name)
- [Pruning withdrawal history](#pruning-withdrawal-history)
- [Renaming packages within a publisher](#renaming-packages-within-a-publisher)
- [Signed catalog format](#signed-catalog-format)
  - [Root envelope](#root-envelope)
  - [Root payload fields](#root-payload-fields)
  - [Shard fields](#shard-fields)

## Keys and where they live

CPS separates package authentication from mirror transport. Your publisher keys
sign the catalog itself, while your mirror's
[TUF](https://theupdateframework.github.io/specification/latest/) keys
authenticate downloads and freshness.

> **Warning:** Keep these two layers strictly separate. A stolen TUF key cannot
> add a package to your catalog, and a stolen catalog key cannot reach mirror
> clients without the TUF `targets`, `snapshot`, and `timestamp` keys.

| Key | Signs | Used for | Keep it |
| --- | --- | --- | --- |
| Publisher **root keys** | Trust root versions | Creating, renewing, rotating, and revoking keys | Offline, with separate holders or air-gapped machines. Never on the signing host. |
| Publisher **catalog keys** | Catalog roots | Every publication, withdrawal, profile refresh, and re-signed catalog | On the signing host, outside the publishing repository and the mirror, or in a token or KMS |
| **Builder keys** | Build attestations | Each build | On the build worker. They belong to the worker, not to the trust root. |
| TUF **root** keys | The mirror's `root.json` | Creating and rotating the mirror root | Offline |
| TUF **targets** and `objects-*` keys | The mirror's content targets | Each release that changes the catalog | Supplied only for deployments, ideally from a token |
| TUF **snapshot** key | The mirror's snapshot | Each release, and a refresh shortly before the snapshot expires | On the signing host |
| TUF **timestamp** key | The mirror's timestamp | Each release and the routine refresh | On the host that runs the refresh |

Every signing option accepts either a key file or an
[external signer](mirrors.md#external-signer-protocol), so any of these keys can
live inside a PKCS#11 token, an HSM, or a cloud KMS.

Related key guides:
- Builder keys: [Building and publishing with signed evidence](../maintainer/builds.md#building-and-publishing-with-signed-evidence)
- TUF keys: [Serve a mirror](mirrors.md#release-keys-and-external-signers)
- Timestamp-only mirror refresh: [Refreshing metadata without the targets key](mirrors.md#refreshing-metadata-without-the-targets-key)

## Create the trust root

CPS refuses to publish into a repository that has no trust root. Start with a
single key for local testing, or set up a threshold root for production.

### A single-key repository

For local testing, one Ed25519 key acts as both root key and catalog key:

```sh
umask 077
openssl genpkey -algorithm ED25519 -outform DER -out private.der
cps repo trust init --repo repo --publisher canopa --key private.der
```

This writes `repo/trust/1.json` (valid for one year unless you pass `--expires`)
and prints the key's SHA-256 fingerprint. The
[disposable directory walkthrough](../quickstart.md#try-cps-in-a-disposable-directory)
uses this setup.

### A threshold trust root

In production, keep offline root keys away from online catalog keys and require
multiple signers. Here, three people hold root keys with a 2-of-3 threshold, and
two catalog keys must both sign every catalog.

First, have each root holder generate a key on their own machine, and generate
each catalog key on the signing host. Share only the `.pub` files:

```sh
umask 077
openssl genpkey -algorithm ED25519 -outform DER -out root-a.der
openssl pkey -inform DER -in root-a.der -pubout -outform DER -out root-a.pub
```

Next, draft version 1 on the publishing host, collect detached signatures from
at least two root holders, and commit:

```sh
cps repo trust draft --repo repo --publisher canopa \
    --root-key root-a.pub --root-key root-b.pub --root-key root-c.pub --root-threshold 2 \
    --catalog-key catalog-a.pub --catalog-key catalog-b.pub --catalog-threshold 2 \
    --output trust-1.draft
cps repo trust sign --draft trust-1.draft --key root-a.der --output root-a.sig
cps repo trust sign --draft trust-1.draft --key root-b.der --output root-b.sig
cps repo trust commit --repo repo --draft trust-1.draft --signature root-a.sig --signature root-b.sig
```

`commit` checks the signatures against the declared thresholds and writes
`repo/trust/1.json`. Deliver that file through your client provisioning channel
and publish the root key fingerprints separately.

Clients can inspect fingerprints with `cps repo trust show trust-root.json` or
pin them with `cps publisher add --expect-root-key`. See
[Pinned trust roots](../client/publishers.md#pinned-trust-roots).

<details markdown="1">
<summary>Draft signature format and defaults</summary>

- Each detached signature file stores one JSON object per line with the key ID
  and signature.
- Both `--root-threshold` and `--catalog-threshold` default to `1`.
- Expiry defaults to one year unless overridden with `--expires`.

</details>

## Publish packages

In a local repository without a publish policy, publish a manifest and its
prototype tree directly:

```sh
cps publish manifests --repo repo --proto proto --key private.der hello.kdl
```

CPS validates the manifest, stores the payloads and catalog, and updates
`repo/current` with the new catalog digest. It rejects any action under `var`
([packages never ship `var`](../maintainer/manifests.md#packages-never-ship-var-declare-it-with-tmpfilesd-and-sysusersd))
or `usr/lib/sysimage/cps`.

> **Note:** For a protected repository, install your
> [publishing policy](#publishing-policy) before the very first publication. To
> serve packages over HTTPS, [export and sign a mirror](mirrors.md).

### Build and publish a kernel livepatch

A livepatch series targets one exact deployed kernel build. Prepare a fresh copy
of that release's configured x86-64 kernel build tree (with `CONFIG_LIVEPATCH`
and `CONFIG_KLP_BUILD` enabled, `vmlinux` and `scripts/sign-file` already built,
and `patchutils` installed for `recountdiff`), then build and publish:

```sh
cps kernel livepatch build \
    --kernel-tree /build/linux --vmlinux /releases/linux/vmlinux \
    --module canopa_livepatch_2026_01 \
    --signing-key /secure/kernel-signing.pem \
    --signing-cert /secure/kernel-signing.x509 \
    --publisher canopa --package livepatch/server-2026-01 --version 1.0-0 \
    --output prepared-livepatch fixes/*.patch

cps publish manifests --repo repo --proto prepared-livepatch/proto \
    --key private.der prepared-livepatch/manifest.kdl
```

List patch files in application order, and use `--jobs N` (`-j N`) to control
parallelism. Always start from a fresh copy of `--kernel-tree`, because
`scripts/livepatch/klp-build` modifies the tree in place.

> **Warning:** Keep the kernel module signing key outside both the source tree
> and the published package. Once the module is signed, preserve its exact bytes
> through packaging and distribution.

For a [protected repository](#publishing-policy), pass the signed module as a
digest-pinned input to an approved recipe, copy it verbatim into the prototype
tree, and publish the bundle with `cps publish bundle` or `cps publish release`.
See [Apply a livepatch](../client/system.md#apply-a-livepatch) for client
commands.

<details markdown="1">
<summary>Livepatch build details and requirements</summary>

- You need the deployed kernel release's unstripped `vmlinux`, source tree,
  `.config`, toolchain, and build settings, plus a module signing key and
  certificate trusted by that kernel.
- CPS checks that the GNU build ID of the build tree's `vmlinux` matches
  `--vmlinux` before running Linux's `scripts/livepatch/klp-build`.
- `cps kernel livepatch build` takes an exclusive lock on `--kernel-tree` and
  sets `architecture="x86_64"` on the generated manifest.
- Each new cumulative livepatch series for the same kernel build must include
  previous fixes and use a new `--module` name.
- CPS signs the uncompressed module with SHA-256, places it under
  `usr/lib/livepatch/<kernel-build-id>/`, and records the signed module's digest
  in the manifest at publication time.
- Deliver the catalog and payloads through your usual [signed mirror](mirrors.md).

</details>

### Publish many packages in one catalog

Pass multiple manifests sharing one prototype tree to sign one catalog for the
whole batch:

```sh
cps publish manifests --repo repo --proto proto --key private.der manifests/*.kdl
```

If any manifest fails validation, `repo/current` stays untouched. For built
packages, group bundles in a single
[release file](#publish-a-coordinated-release), and see
[Plan builds across recipes](../maintainer/orchestration.md) to order builds and
compute rebuild impact.

<details markdown="1">
<summary>How batched publication stays fast</summary>

- A catalog consists of a signed root committing to up to 256 content-addressed
  shards, one per one-byte SHA-256 prefix of package names (see
  [Signed catalog format](#signed-catalog-format)).
- A plain batch reads and rewrites only the shards containing published names,
  writes objects without per-object `fsync`, and syncs the repository filesystem
  once before writing the signed root.
- Protected repositories and bundle publications still validate the complete
  catalog.

</details>

### Enable catalog file indexes

To speed up [`cps search --file`](../client/queries.md#find-which-package-ships-a-file)
on clients and index-only caches, turn on signed per-shard basename indexes:

```sh
cps repo index-files --repo repo --key private.der
```

This publishes a successor catalog with `file_index: true` in the root and a
content-addressed basename index per shard under `file-indexes/`. Once enabled,
later publications update affected shard indexes automatically, and mirror
export and sync distribute them alongside the catalog.

### Sign with several catalog keys or an external signer

Every `--key` option (and `CPS_RELEASE_SIGNING_KEY`) accepts either a private
key file (`PATH` or `file:PATH`) or an external signer (`command:DESCRIPTOR`).
Repeat `--key` until you supply the exact catalog threshold from the newest
trust root version:

```sh
cps publish manifests --repo repo --proto proto \
    --key command:/etc/cps/signers/catalog-a.signer.kdl \
    --key command:/etc/cps/signers/catalog-b.signer.kdl hello.kdl
```

Using separate external signers lets each catalog key live under separate
administrative control (for example, in separate HSM partitions) even though
one command collects the signatures.

<details markdown="1">
<summary>Signer validation details</summary>

- CPS rejects any key not listed as a catalog key in the newest trust root
  version, and requires the exact catalog threshold count.
- An external signer's declared `public-key` must match the key in the trust
  root; CPS verifies every returned signature against it and passes
  `CPS_SIGNER_CONTEXT` set to `catalog`, `trust-root`, or `attestation`.
- See [External signer protocol](mirrors.md#external-signer-protocol) for the
  descriptor format and helper specification.

</details>

## Publishing policy

To require signed build attestations, place `publish-policy.kdl` inside the
repository directory **before your first publication**. Builder key paths
resolve relative to that directory:

```kdl
schema-version 1 kind="publish-policy"
publisher "canopa" {
    builder-key "builder-public.der"
    approve "demo/hello" version="1.0.0-0" sha256="<reviewed recipe SHA-256>"
}
```

Once a policy is active, the repository only accepts packages through
`cps publish bundle` and `cps publish release`. CPS verifies the builder key and
recipe digest against `publish-policy.kdl` directly and signs the protection
flag into the catalog.

<details markdown="1">
<summary>Policy enforcement rules and ELF dependency checks</summary>

- Approve each reviewed recipe separately for every package version. A
  [multi-package recipe](../maintainer/builds.md#building-several-packages-from-one-recipe)
  needs an `approve` entry with the same digest for each package it produces.
- Once the protection flag is signed into the catalog, later publications fail
  if `publish-policy.kdl` is missing. Keep bootstrap packages in a separate
  toolchain repository.
- Mirror export carries package attestations while leaving local policy and key
  files on the publishing host.
- Each build attestation covers the exact published manifest, including
  [generated shared-library dependencies](../maintainer/manifests.md#generated-shared-library-dependencies)
  (`cap/elf/...`) derived from ELF payloads. Publication re-derives those
  declarations from the stored payloads and requires an identical manifest
  digest, so nothing can be added, dropped, or altered between build and
  catalog. Independent rebuilders reproduce the same declarations from the same
  payloads.

</details>

### Verify toolchains offline

For distribution repositories, turn on `verify-toolchains=#true` before the
first publication and point each approval at a local `toolchain-config`:

```kdl
schema-version 1 kind="publish-policy"
publisher "canopa" verify-toolchains=#true {
    builder-key "builder-public.der"
    approve "demo/hello" version="1.0.0-0" sha256="<reviewed recipe SHA-256>" toolchain-config="../review-toolchain.kdl"
}
```

At publication time, CPS resolves every requested tool and transitive dependency
offline from your local catalogs and compares the full selection against the
signed build statement. It never installs tools or fetches payloads.

<details markdown="1">
<summary>Toolchain verification rules</summary>

- `toolchain-config` resolves relative to the publishing repository and accepts
  publisher blocks for the recipe's pinned publishers.
- Resolution uses the recipe's pinned catalog digests, solver version, and any
  builder trust configured for those toolchain publishers.
- You can set `toolchain-config` on individual approvals even without the
  repository-wide flag. Once `verify-toolchains=#true` is set, every approval
  requires one, and the signed catalog carries the requirement forward across
  releases.

</details>

### Require multiple independent builders

To require independent rebuilds before admission, set `minimum-builders=2` (up
to `16`, default `1`) on the `publisher` node and list one `builder-key` per
worker. Build the same pinned recipe on each separately operated worker, then
pass the extra signed statements with `--witness`:

```sh
cps publish bundle --repo repo --key private.der --builder-key worker-a-public.der \
    --recipe-sha256 "$reviewed_recipe_sha256" \
    --witness worker-b-public.der=worker-b-build/attestation.json worker-a-build
```

CPS counts distinct authorized keys signing the exact same build statement
(including payload hashes and pinned inputs) and stores all signatures together
in the DSSE envelope. See [Archive and verify build evidence](rebuilds.md) to
retain build inputs for rebuilders.

## Publish a coordinated release

Group multiple bundle publications, withdrawals, obsoletions, and renames into
one atomic catalog update with a `publish-release` file. Set `base-sha256` to
the reviewed digest from `repo/current`, or `"empty"` for a brand-new
repository:

```kdl
schema-version 1 kind="publish-release"
release "canopa" base-sha256="<reviewed catalog SHA-256>" {
    bundle "cps://canopa/demo/hello@2.0.0-0" path="hello-build" builder-key="worker-a-public.der" recipe-sha256="<reviewed recipe SHA-256>" {
        witness "worker-b-build/attestation.json" key="worker-b-public.der"
    }
    withdraw "cps://canopa/demo/hello@1.0.0-0"
}
```

Publish the whole release in one command:

```sh
cps publish release --repo repo --key private.der release.kdl
```

> **Warning:** In a `publish-release` file, all `path`, `builder-key`, and
> `witness` paths resolve relative to the release file's directory and must stay
> inside it. Absolute paths and `..` segments are rejected (unlike in
> `publish-policy.kdl`).

To test a candidate before advancing `repo/current`, stage it with `--prepare`,
rehearse it, and then promote with `--expect-catalog SHA256`. See
[Rehearse and promote releases](release-process.md) and
[Checking release composition](profiles.md#checking-release-composition).

<details markdown="1">
<summary>Atomicity, multi-package bundles, and profile-only refreshes</summary>

- CPS checks `base-sha256` under the repository lock and evaluates every action
  against one policy snapshot.
- Each `bundle` action names one package from the build, and CPS publishes every
  package produced by that build together because they share one attestation.
- Readers see a new signed catalog only after every action succeeds. If
  verification fails, `repo/current` stays unchanged (content-addressed objects
  may remain on disk). Historical catalogs stay available for pinned plans.
- When only release profiles change (for example, advancing a companion pin
  without rebuilding packages), update `publish-policy.kdl` and publish a
  release with `refresh-profiles=#true` and the current `base-sha256`. CPS
  reruns profile checks and writes a new catalog if the signed profile records
  changed.

</details>

## Publisher trust root

A publisher trust root defines which keys can sign catalogs, applying TUF's
root/targets separation so local `--repo` directories and HTTPS mirrors share
one trust model. Offline root keys sign trust root versions (never catalogs),
and online catalog keys sign catalog roots.

Each version lives at `trust/<version>.json` in the publishing repository.
Inspect any trust root file or repository with `cps repo trust show`.

> **Warning:** Builder keys do not belong in the trust root. Clients configure
> builder keys in their own
> [build trust](rebuilds.md#verifying-builds-on-images-and-workers) policy and
> publishers in `publish-policy.kdl`, so a compromised root key cannot authorize
> its own builders. CPS rejects any builder key that appears in any trust root
> version carried by a catalog.

<details markdown="1">
<summary>Trust root JSON schema, chaining rules, and 16-version window</summary>

Each trust root file uses the same canonical envelope as a catalog root.
Signatures cover `cps publisher trust root v1`, a newline, and the decoded JSON
payload:

```json
{"publisher":"canopa","version":2,"genesis_sha256":"<64 hex digits>","expires":"2027-11-10T00:00:00Z","root_keys":["<64 hex digits>"],"root_threshold":1,"catalog_keys":["<64 hex digits>","<64 hex digits>"],"catalog_threshold":2}
```

- Keys are sorted, raw Ed25519 public keys in lowercase hex. Each role lists 1
  to 16 keys with a threshold no larger than its key count.
- A key ID (fingerprint) is the SHA-256 of the raw key.
- Version 1 is valid when signed by a threshold of its own root keys.
- Every later version records the SHA-256 of version 1's payload in
  `genesis_sha256` (the publisher's lasting identity) and must be signed by the
  root threshold of both the previous version and the new version.
- Every catalog root embeds the newest 16 versions of the trust history in its
  `trust` field (or all versions while fewer than 16 exist) and is signed under
  the newest version. Successor catalogs must agree on overlapping versions and
  can never revert to an older version.
- Trust history has no length limit, so renewals never run out of versions.
  Clients pin their starting version plus every newer version seen in applied
  catalogs, rejecting gaps, forks, or rollbacks even from a new cache or mirror.
  A client more than 16 versions behind cannot bridge the gap from catalogs
  alone and needs a newer trust root provisioned.

</details>

### Expiry

Every trust root version expires one year from creation unless you pass
`--expires`. Check expiry anytime with `cps repo trust show`.

CPS refuses to publish under an expired trust root, and clients refuse new
current catalogs signed by one. Pinned historical catalogs stay valid even after
their trust root expires.

## Rotate, revoke, and recover keys

Every key change creates a new trust root version signed by your root keys.
Because clients learn about trust root changes from catalogs, always follow a
rotation or revocation with a new publication or a
[re-signed catalog](#re-sign-the-current-catalog), then deploy the mirror.

Omitted flags keep the previous version's values. `--root-key` and
`--catalog-key` accept DER, PEM, or hex public keys, or `command:` descriptors,
and replace that role's entire key list.

### Rotate or revoke keys in one step

When enough root keys are available on one machine, `cps repo trust rotate`
drafts, signs, and stores the next version in one command. Pass enough `--key`
root keys to meet both the old and new root thresholds:

```sh
# Renew the expiry with the same keys.
cps repo trust rotate --repo repo --key root-a.der --key root-b.der

# Move to two of three catalog keys, which revokes every catalog key not listed.
cps repo trust rotate --repo repo --key root-a.der --key root-b.der \
    --catalog-key catalog-a.pub --catalog-key catalog-b.pub --catalog-key catalog-c.pub \
    --catalog-threshold 2

# Replace root key C with D: a threshold of the old and of the new root keys signs.
cps repo trust rotate --repo repo --key root-a.der --key root-b.der \
    --root-key root-a.pub --root-key root-b.pub --root-key root-d.pub
```

Revoking a key just means omitting it from the new version. Publishing commands
reject revoked keys right away, and clients reject new catalogs signed by them
as soon as they see the newer trust root.

### Sign with offline root keys

When root keys live with separate holders or on air-gapped machines, use the
detached `draft`, `sign`, `commit` flow:

```sh
cps repo trust draft --repo repo --catalog-key catalog-a.pub --catalog-key catalog-c.pub --output trust-2.draft
cps repo trust sign --draft trust-2.draft --key root-a.der --output root-a.sig
cps repo trust sign --draft trust-2.draft --key command:/etc/cps/signers/root-b.signer.kdl --output root-b.sig
cps repo trust commit --repo repo --draft trust-2.draft --signature root-a.sig --signature root-b.sig
cps repo trust show repo
```

`commit` checks both thresholds and verifies that the draft is the next version
before writing `trust/<version>.json`. You can also pass `--key` to `commit` for
any root keys present on the publishing host.

### Re-sign the current catalog

To publish the exact current catalog under the newest trust root version without
changing any packages:

```sh
cps repo resign --repo repo \
    --key catalog-a.der --key catalog-c.der --base "$(cat repo/current)"
```

This writes a successor catalog with the next sequence number while reusing
every shard. [Export and deploy](mirrors.md) it as usual, and renew and re-sign
well before `expires`.

### Recover from a compromised catalog key

Act immediately if an online catalog key is exposed:

1. Have your root key holders sign a new trust root version that removes the
   compromised key and adds its replacement (using `rotate` or the detached
   flow).
2. Run `cps repo resign` on the current catalog with the new catalog keys,
   update `CPS_RELEASE_SIGNING_KEY` on the signing host, and deploy the mirror.
3. Update client bootstrap material with the newest trust root or its root key
   fingerprints. Mirror URL discovery automatically serves the newest version as
   `trust-root.json`.

<details markdown="1">
<summary>Exposure window during catalog key recovery</summary>

- Clients that accept the recovery catalog record the new trust root version in
  their checkpoint and reject any later catalog signed under the old version.
- Delivering a forged catalog over your mirror would also require the mirror's
  TUF `targets`, `snapshot`, and `timestamp` keys.
- Clients that have not refreshed since the compromise can still accept an
  attacker-signed catalog until TUF freshness or the old trust root expires.
- Any client that already accepted an attacker's catalog may reject the recovery
  catalog as a rollback or fork and must be reprovisioned.

</details>

### Recover from a compromised or lost root key

If you still hold a threshold of current root keys, rotate immediately to a
fresh set of root keys.

> **Warning:** If you lose a root threshold or an attacker obtains one, you must
> create a brand-new trust root and reprovision it to all clients. Without a
> threshold you cannot sign a successor version, and an attacker with a
> threshold can sign a forked history (clients already on a newer version reject
> forks, but older clients remain exposed).

## Withdrawing and obsoleting packages

### Withdraw a single version

Withdraw one exact package version with your catalog keys, then deploy a new TUF
release:

```sh
cps repo withdraw --repo repo --key private.der cps://canopa/demo/hello@1.0.0-0
cps repo withdrawals --repo repo --trust-root repo/trust/1.json
```

Pass `--json` to `cps repo withdrawals` for machine-readable output.

<details markdown="1">
<summary>What a withdrawal guarantees</summary>

- The signed withdrawal records the original manifest digest and permanently
  prevents reusing that package ID.
- Any cache that has seen the withdrawal rejects later releases that drop or
  alter it.
- New installs pick from remaining active versions. Already-installed withdrawn
  versions stay eligible for ordinary retention until upgraded or removed, and
  saved plans keep using their pinned catalogs.
- The publishing repository and existing caches retain fetched payloads and
  build evidence for recovery and auditing, while fresh caches fetch objects
  only for active versions.
- Withdrawal records remain in every successor catalog until you
  [prune withdrawal history](#pruning-withdrawal-history).

</details>

### Obsolete a package name

To retire a package name in a rolling release, add an `obsolete` action to your
`publish-release` file with a cutoff version newer than every previously
published version of that package:

```kdl
schema-version 1 kind="publish-release"
release "canopa" base-sha256="<reviewed catalog SHA-256>" {
    obsolete "cps://canopa/library/retired@2.0.0-0"
}
```

Inspect active cutoffs with
`cps repo obsoletions --repo repo --trust-root repo/trust/1.json` (also accepts
`--json`).

<details markdown="1">
<summary>How obsoletion behaves on clients</summary>

- CPS withdraws active versions of the package and signs the cutoff into the
  same catalog. New install and update plans cannot select versions at or below
  the cutoff.
- If an image has the package installed from a selected publisher offering no
  newer version, resolving a transaction removes it when remaining dependencies
  allow (coordinate dependent updates in the same release). Local configuration
  edits are preserved under ordinary image rules.
- Obsoletion reserves the package name at the publisher's position in search
  order. A higher version can reintroduce the package later while keeping the
  cutoff and earlier withdrawals in signed history; saved plans still use their
  pinned catalogs.

</details>

## Pruning withdrawal history

Long-lived distributions accumulate withdrawals over time. To bound catalog
size, prune withdrawals recorded at or before a given catalog sequence:

```sh
cps repo prune-withdrawals --repo repo --key private.der \
    --base "$reviewed_catalog_sha256" --through 120
```

Each pruned withdrawal becomes a compact `retired` record that keeps the
manifest digest and withdrawal sequence while dropping build evidence and
rebuild inputs. Auditing build evidence for a retired version requires a
historical catalog from before the cutoff.

<details markdown="1">
<summary>Pruning guarantees and limits</summary>

- The cutoff is signed into the catalog root as `pruned_through`, can only move
  forward, and cannot exceed the current sequence. Clients accept the conversion
  only through `pruned_through` with matching manifest digests and reject any
  other history change as a fork.
- A retired package ID can never be republished, and installed copies still
  verify against later catalogs.
- Withdrawals referenced by a signed release profile composition are preserved.
- Historical catalogs keep their full records (the publishing repository never
  deletes catalog roots or shards), so saved plans, image locks, and pinned
  profiles keep resolving while their objects are available.

</details>

## Renaming packages within a publisher

Publish the successor package first (or include its bundle in the same release),
update anything that depends on the old name, and add a `rename` action to your
`publish-release` file:

```kdl
schema-version 1 kind="publish-release"
release "canopa" base-sha256="<reviewed catalog SHA-256>" {
    rename "cps://canopa/apps/old-editor@2.0.0-0" to="apps/editor"
}
```

Operators can preview the rename transaction on clients with
`cps upgrade --dry-run` or `cps upgrade --check --json`.

<details markdown="1">
<summary>Client behavior and edge cases during renames</summary>

- The source version acts as an obsoletion cutoff (must be newer than every
  published version of the old name) and permanently retires the old name. Later
  releases can rename the successor again; clients skipping releases follow the
  chain to the final name.
- `cps upgrade` removes the installed source and installs its successor from the
  same publisher in one transaction, preserving explicit install intent and
  keeping automatic dependencies automatic (unless another explicit request or
  the signed profile marks the successor explicit).
- CPS blocks the upgrade if the installed source is frozen, if the successor
  cannot satisfy freezes or other constraints, or if the successor is installed
  from another publisher. If the source belongs to a protected signed
  composition, the new signed profile must include the successor.
- Other catalog-based package changes wait until the rename has been applied.

</details>

## Signed catalog format

A catalog consists of a small signed **root** committing by SHA-256 to
content-addressed **shards**. The **catalog digest** used in pins is the SHA-256
of the exact bytes of the stored root.

### Root envelope

The root lives at `catalogs/<digest>` as compact JSON:

```json
{"signed":"<base64 of the root payload>","signatures":[{"keyid":"<SHA-256 of the Ed25519 public key>","sig":"<128 lowercase hex digits>"}]}
```

<details markdown="1">
<summary>Canonical signing and encoding rules</summary>

- Each signature covers `cps signed catalog root v1`, a newline, and the exact
  decoded payload.
- Encoding must be canonical: padded standard base64, lowercase hex, compact
  JSON without escapes, and signatures sorted by unique key ID.
- A root must carry the exact catalog-threshold count of valid signatures from
  distinct catalog keys in the newest trust root version in `trust`, so one
  signed root has only one valid byte representation.

</details>

### Root payload fields

<details markdown="1">
<summary>Root payload JSON field reference</summary>

| Field | Meaning |
| --- | --- |
| `format` | `1`. |
| `publisher` | Publisher name. |
| `sequence` | Catalog sequence. The first catalog has sequence 1; each successor increases it. |
| `shards` | Map from a two-hex-digit prefix to the SHA-256 of that shard. Empty shards are omitted. |
| `file_index` | `true` when every shard carries a signed file index. |
| `attestations_required`, `toolchains_verified`, `source_archives_required`, `profiles_required` | Protection flags. Once set, successors keep them. |
| `pruned_through` | Withdrawal retention cutoff, see [Pruning withdrawal history](#pruning-withdrawal-history). |
| `renames`, `release_profiles` | Signed renames and composition profiles. |
| `trust` | The newest 16 [trust root](#publisher-trust-root) envelopes, oldest first, ending with the version the catalog is signed under. |

</details>

### Shard fields

Each shard holds records for every package name whose SHA-256 starts with its
two-hex-digit prefix (up to 256 shards per catalog), stored at
`catalog-shards/<digest>` as compact JSON with `format` `1`, `publisher`, and
`prefix`.

<details markdown="1">
<summary>Shard JSON map reference and manifest verification</summary>

| Field | Keyed by | Value |
| --- | --- | --- |
| `entries` | package ID | Active version: `manifest` digest, optional `architecture` and `summary`, and the dependency summary `depends` and `provides`. |
| `attestations` | package ID | Build attestation digest. |
| `build_inputs` | package ID | Archived recipe and reviewed manifest digests, plus `sources_archived`. |
| `withdrawals` | package ID | Withdrawn entry, its attestation, and the `sequence` that withdrew it. |
| `retired` | package ID | Pruned withdrawal: `manifest` digest and `withdrawn` sequence. |
| `obsoletions` | package name | Obsoletion cutoff. |
| `file_index` | | Digest of this shard's basename index in `file-indexes/`. |

The dependency summary duplicates the manifest's dependencies and provided
capabilities (including generated `cap/elf/...` declarations) so the planner can
resolve from signed summaries and fetch full manifests only for selected
packages. CPS rejects any manifest whose dependencies, capabilities,
architecture, or summary differ from its catalog entry.

</details>
