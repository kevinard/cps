# Archive and verify build evidence

[Documentation](../README.md) · [Publishers](README.md)

Archive the reviewed recipes, templates, and sources of your builds so anyone
can reproduce a published package and verify it against your signed catalog.
Images and build workers can also enforce builder signatures independently of
your publishing policy.

## On this page

- [Archive build inputs](#archive-build-inputs)
- [Archive build sources](#archive-build-sources)
  - [Require source archives on new publications](#require-source-archives-on-new-publications)
  - [Enable source archiving on an existing repository](#enable-source-archiving-on-an-existing-repository)
- [Rebuilding a published package](#rebuilding-a-published-package)
  - [Step 1: Sync the pinned toolchain catalogs](#step-1-sync-the-pinned-toolchain-catalogs)
  - [Step 2: Extract inputs, fetch sources and toolchain, rebuild, and verify](#step-2-extract-inputs-fetch-sources-and-toolchain-rebuild-and-verify)
  - [Fetching sources from the publisher's archive](#fetching-sources-from-the-publishers-archive)
- [Archive mirrors for older pins](#archive-mirrors-for-older-pins)
- [Verifying a rebuild](#verifying-a-rebuild)
  - [Inspect an admitted attestation without rebuilding](#inspect-an-admitted-attestation-without-rebuilding)
  - [Compare a rebuilt bundle against the signed release](#compare-a-rebuilt-bundle-against-the-signed-release)
  - [Verify a signed witness rebuild](#verify-a-signed-witness-rebuild)
- [Verifying builds on images and workers](#verifying-builds-on-images-and-workers)
  - [Configure build trust on a new image or toolchain](#configure-build-trust-on-a-new-image-or-toolchain)
  - [Enable or replace build trust on an existing image](#enable-or-replace-build-trust-on-an-existing-image)
  - [Offline receipts and auditing](#offline-receipts-and-auditing)
  - [Emergency builder key revocation](#emergency-builder-key-revocation)

## Archive build inputs

Turn on input archiving on the `publisher` node in `publish-policy.kdl` to
record the exact reviewed recipe and manifest templates for every published
package:

```kdl
archive-build-inputs=#true
```

CPS requires version 1 build provenance and signs the recipe and template
digests into the catalog. Both full and index-only mirror sync carry those
archived inputs, including inputs for withdrawn versions.

<details markdown="1">
<summary>Multi-package recipes and backfilling older versions</summary>

- Every package produced by a multi-package recipe records the same recipe and
  templates.
- Later releases keep existing records automatically and add records for new
  packages.
- To backfill inputs for a version published before you enabled archiving,
  republish the original bundle with its original attestation.

</details>

## Archive build sources

When upstream licenses allow redistribution, archive source tarballs straight
into your repository from your build source cache so rebuilders never depend on
upstream URLs staying online.

### Require source archives on new publications

Enable both flags on the `publisher` node in `publish-policy.kdl`
(`require-source-archives=#true` requires `archive-build-inputs=#true`):

```kdl
archive-build-inputs=#true require-source-archives=#true
```

Then pass `--source-cache` when publishing:

```sh
cps publish release --repo repo --key release-private.der \
    --source-cache publisher-source-cache release.kdl
```

> **Warning:** Once a signed catalog requires source archives, every later
> release carries that requirement forward.

<details markdown="1">
<summary>Source archiving behavior and edge cases</summary>

- `cps publish bundle` accepts the same `--source-cache` flag.
- `cps publish release --source-cache` fails if the release has no `bundle`
  actions.
- CPS checks every source byte against the reviewed recipe before advancing the
  catalog and reuses verified sources already stored in the repository.
- Recipes with no sources need no cache.
- With `archive-build-inputs=#true` alone, passing `--source-cache` archives
  sources for that publication without making source archiving mandatory.

</details>

### Enable source archiving on an existing repository

Before turning on `require-source-archives=#true` on a repository that already
has published versions, backfill every existing version (including withdrawn
ones). If any version predates recipe archiving, republish its original bundle
and attestation first so its `build_inputs` record exists.

Next, attach the verified sources to each build and export with
`--include-sources`:

```sh
cps repo archive-sources --repo repo --key release-private.der \
    --source-cache publisher-source-cache cps://canopa/demo/hello@1.0.0-0
cps repo export --repo repo --trust-root canopa.trust.json \
    --include-sources --output source-mirror-targets
```

Sign the exported targets through your usual [TUF release process](mirrors.md).
Once the catalog requires source archives, `cps repo export` includes source
targets automatically.

<details markdown="1">
<summary>How source backfills and mirror sync interact</summary>

- `cps repo archive-sources` attaches the shared sources to every package from
  the build, runs offline using the current catalog, archived rebuild inputs,
  and version 1 attestation, and signs the archive record only after verifying
  every pinned source.
- Later catalogs preserve the record, and archived sources stay available even
  after a package is withdrawn.
- Mirror sync checks signed source target digests and sizes before promoting
  the catalog, while both full and index-only sync leave downloading source
  bytes for an explicit `cps source fetch-archived`.

</details>

## Rebuilding a published package

> **Note:** If you only want to install build dependencies onto a live system
> using current catalogs, run
> [`cps install --build-deps PACKAGE`](../client/system.md#install-a-packages-build-dependencies).
> Use the steps below when you need to reproduce the exact historical pinned
> build environment.

### Step 1: Sync the pinned toolchain catalogs

Each archived recipe pins the exact toolchain catalog digests from the original
build. Sync each toolchain publisher cache with its pinned digest and point your
`toolchain.kdl` at those caches:

```sh
cps repo sync --repo /var/lib/cps/build/canopa --tuf-root tuf-root.json \
    --url "$mirror_url" --trust-root canopa.trust.json \
    --index-only --require-catalog "$catalog_sha256"
```

Repeat `--require-catalog` when provisioning one cache for multiple recipes.
The mirror must advertise each digest as current or retain it via
`cps repo export --retain-catalog`.

### Step 2: Extract inputs, fetch sources and toolchain, rebuild, and verify

```sh
recipe=$(cps repo rebuild-inputs --repo /var/lib/cps/canopa \
    --trust-root canopa.trust.json --output reviewed cps://canopa/demo/hello@1.0.0-0)
cps source fetch --cache source-cache "$recipe"
cps recipe fetch-toolchain --toolchain-config toolchain.kdl "$recipe"
cps build --toolchain-config toolchain.kdl --source-cache source-cache \
    --check-reproducible --output rebuilt "$recipe"
cps repo verify-rebuild --repo /var/lib/cps/canopa \
    --trust-root canopa.trust.json --bundle rebuilt cps://canopa/demo/hello@1.0.0-0
```

`cps repo rebuild-inputs` verifies the archived files against the signed
catalog and attestation, extracts the recipe and templates into a clean
directory, and prints the recipe path. `cps recipe fetch-toolchain` downloads
and checks the pinned toolchain payloads, and `cps build` runs completely
offline.

<details markdown="1">
<summary>Details for rebuild-inputs and fetch-toolchain</summary>

- `cps repo rebuild-inputs` preserves each template's relative path, writes the
  original attestation beside the recipe directory, and extracts the same inputs
  for any package in a multi-package build. Pass `--catalog SHA256` to target a
  cached historical catalog.
- `cps recipe fetch-toolchain` requires an explicit `--toolchain-config` (it
  ignores `CPS_TOOLCHAIN_CONFIG`) and resolves with the same solver and builder
  trust policy used by `cps build`.
- `cps build` re-verifies every fetched toolchain payload before running.

</details>

### Fetching sources from the publisher's archive

When the publisher archives sources, pull them from a local repository or
synced mirror instead of upstream URLs by replacing `cps source fetch` in Step 2:

```sh
cps source fetch-archived --repo /var/lib/cps/canopa \
    --trust-root canopa.trust.json --cache source-cache cps://canopa/demo/hello@1.0.0-0
```

CPS checks the TUF target digest and size against the verified recipe before
writing into `source-cache`, and valid cached files can be reused offline. Pass
`--catalog` for a historical release. For sources without upstream URLs, import
them with `cps source import` or `cps source fetch --from`.

To find which packages a library change requires rebuilding and in what order,
see [Plan builds across recipes](../maintainer/orchestration.md).

## Archive mirrors for older pins

If a recipe pins a toolchain catalog that has aged out of your live mirror's
retention window, publish a dedicated TUF archive for that exact catalog.

First, export the historical catalog from a repository that still holds it and
its objects (CPS verifies it against the publisher's current catalog first):

```sh
cps repo export --repo toolchain-repo --trust-root tools.trust.json \
    --archive-catalog "$catalog_sha256" --output archive-targets
```

Sign `archive-targets` as a separate TUF repository and distribute its root to
rebuilders. On each rebuilder, sync one archive cache per catalog pin and point
`toolchain.kdl` at it:

```sh
cps repo sync --repo "cache/tools/$catalog_sha256" --tuf-root archive-root.json \
    --url "$archive_url" --trust-root tools.trust.json --index-only \
    --archive-catalog "$catalog_sha256"
```

<details markdown="1">
<summary>How archive mirrors behave</summary>

- Archive mirrors have no live catalog pointer and keep independent TUF replay
  state. CPS checks the exact pin in the signed archive metadata on sync and on
  every subsequent fetch.
- Both `cps repo rebuild-inputs` and `cps source fetch-archived` work against
  an archive cache when given an explicit `--catalog` pin.
- Required source targets are exported automatically; pass `--include-sources`
  to include optional sources recorded by the archived catalog.

</details>

## Verifying a rebuild

### Inspect an admitted attestation without rebuilding

To print the signed DSSE build attestation recorded for a package:

```sh
cps repo attestation --repo /var/lib/cps/canopa \
    --trust-root canopa.trust.json cps://canopa/demo/hello@1.0.0-0
```

### Compare a rebuilt bundle against the signed release

`cps repo verify-rebuild` (pass `--catalog SHA256` for a historical catalog)
checks that your local rebuild matches the signed release byte for byte:
the recipe and templates, every expanded and published manifest (including
[generated shared-library dependencies](../maintainer/manifests.md#generated-shared-library-dependencies)),
and every payload's length and digest. Undeclared files in the payload tree are
rejected.

Because an admitted attestation covers every package a recipe builds, verifying
any one package checks the entire set. Your rebuild must reproduce every
package, and each catalog entry must reference the same attestation.

### Verify a signed witness rebuild

To verify an independent builder's signed rebuild, build with `--key` and pass
that builder's provisioned public key to `cps repo verify-rebuild --witness-key`.
CPS verifies the witness signature over the same build statement (including the
resolved toolchain and source pins) and confirms the witness key is distinct
from both the publisher and the builders who signed the admitted statement.

## Verifying builds on images and workers

Images and build workers can require builder signatures directly, independent of
any publisher's admission policy. Always provision worker public keys through a
channel separate from the package repository.

### Configure build trust on a new image or toolchain

Add a `build-trust` block inside a `publisher` block in your image or toolchain
config (`minimum-builders` defaults to `1`):

```kdl
schema-version 1 kind="image-config"
publisher "canopa" {
    repository "/var/lib/cps/canopa"
    trust-root "/etc/cps/keys/canopa.trust.json"
    build-trust minimum-builders=2 {
        builder-key "/etc/cps/keys/worker-a.der"
        builder-key "/etc/cps/keys/worker-b.der"
    }
}
```

Pass the file to `cps image create --config` to store the public keys in the
image state, or pass `cps publisher add --build-trust builders.kdl` when adding
a publisher to an existing image.

<details markdown="1">
<summary>What build trust enforces</summary>

- Every package entering or changing in an image is checked against its pinned
  catalog's evidence, and the check runs again when applying a saved plan.
- With `--toolchain-config`, CPS checks selected build inputs before
  materializing the toolchain.
- Signatures must come from distinct configured builders that never appear in
  the publisher's trust root history.
- Version 1 attestations cover the exact published manifest and payload digests.
  For multi-package recipes, CPS checks the statement entries for the specific
  package being installed. Cached evidence works offline.

</details>

### Enable or replace build trust on an existing image

Put the policy in a standalone KDL file (relative key paths resolve from that
file's directory):

```kdl
schema-version 1 kind="build-trust"
build-trust minimum-builders=2 {
    builder-key "worker-a.der"
    builder-key "worker-b.der"
}
```

Apply the policy and audit what is already installed:

```sh
cps publisher set-build-trust --root image --policy builders.kdl canopa
cps publisher audit-builds --root image canopa
```

### Offline receipts and auditing

When you apply a guarded plan, CPS archives each admitted package's signed
attestation, catalog digest, and trust root history inside the image database,
carrying them across boot environments. `cps publisher audit-builds` rechecks
those receipts offline against the installed manifest, trust root history, and
current builder policy.

<details markdown="1">
<summary>Pre-save audit and receipt archiving details</summary>

- When an image holds a signed catalog archive, `audit-builds` requires the
  archived envelope to match the attestation digest admitted by the publisher
  for that exact manifest (the same check runs when reusing archived evidence
  during a signed profile upgrade).
- By default, `set-build-trust` verifies the current or profile-pinned
  catalog's trust root history and audits every installed package before saving
  the policy.
- For packages without an archived receipt, it checks the installed manifest
  against the signed catalog and reads evidence from the repository cache
  (including cached withdrawn packages). Running `set-build-trust` with the
  same policy archives that evidence for future offline audits.
- If evidence comes from a later catalog, CPS keeps one extra signed catalog
  per publisher to authenticate the receipt offline without advancing the
  image's applied catalog checkpoint.

</details>

### Emergency builder key revocation

> **Warning:** If a builder key is compromised and you need to revoke it right
> away (even while the repository is offline), run
> `cps publisher set-build-trust --future-only`, then run
> `cps publisher audit-builds` to find any already-installed packages whose
> evidence fails the new policy.

Changing build trust requires a clean transaction state, applies only to the
named root, invalidates unapplied saved plans, and leaves the image's boot
identity unchanged.
