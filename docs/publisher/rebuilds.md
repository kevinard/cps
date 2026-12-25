# Archive and verify build evidence

[Documentation](../README.md) · [Publishers](README.md)

Archive the reviewed recipes, templates, and sources of your builds so anyone
can reproduce a published package and verify it against your signed catalog.
Images and build workers can also enforce builder signatures independently of a
publisher's admission policy. See
[cps-repo(1)](../reference/man/cps-repo.1) and
[cps-publisher(1)](../reference/man/cps-publisher.1) for all command flags.

## On this page

- [Archive build inputs](#archive-build-inputs)
- [Archive build sources](#archive-build-sources)
- [Rebuilding a published package](#rebuilding-a-published-package)
- [Keep older toolchains available](#keep-older-toolchains-available)
- [Verifying a rebuild](#verifying-a-rebuild)
- [Reproducibility registry](#reproducibility-registry)
- [Verifying builds on images and workers](#verifying-builds-on-images-and-workers)

## Archive build inputs

Set `archive-build-inputs=#true` on the `publisher` node in
`publish-policy.kdl` to archive the exact reviewed recipe and manifest templates
for every published package. CPS requires version 1 build provenance and signs
the input digests into the catalog; both full and index-only mirror sync carry
them (including for withdrawn versions). To backfill a version published before
archiving was enabled, republish its original bundle and attestation.

## Archive build sources

When licenses permit redistribution, archive source tarballs directly in your
repository so rebuilders do not depend on upstream URLs staying online.

### Require source archives on new publications

Enable both flags in `publish-policy.kdl` (`require-source-archives=#true`
requires `archive-build-inputs=#true`), then pass `--source-cache` to
`cps publish release` or `cps publish bundle`:

```kdl
archive-build-inputs=#true require-source-archives=#true
```

```sh
cps publish release --repo repo --key release-private.der \
    --source-cache publisher-source-cache release.kdl
```

CPS verifies every source byte against the reviewed recipe before advancing the
catalog (reusing sources already stored in the repo). Note that
`cps publish release --source-cache` fails if the release has no `bundle`
actions.

> **Warning:** Once a signed catalog requires source archives, every later
> release carries that requirement forward.

### Enable source archiving on an existing repository

Before enabling `require-source-archives=#true` on an existing repository,
backfill every published version (including withdrawn ones). Because
`cps repo archive-sources` requires an existing `build_inputs` record, republish
the original bundle and attestation first for any version that predates input
archiving. Then attach verified sources and export with `--include-sources`:

```sh
cps repo archive-sources --repo repo --key release-private.der \
    --source-cache publisher-source-cache cps://canopa/demo/hello@1.0.0-0
cps repo export --repo repo --trust-root canopa.trust.json \
    --include-sources --output source-mirror-targets
```

Sign the export through your usual [TUF release process](mirrors.md). Once the
catalog requires source archives, `cps repo export` includes them automatically.
Mirror sync verifies signed source target digests while leaving source downloads
to an explicit `cps source fetch-archived`.

## Rebuilding a published package

On a machine or image that trusts the publishers, one command fetches the
inputs, rebuilds the package, and compares it with the signed one:

```sh
sudo cps rebuild cps://canopa/demo/hello@1.0.0-0
cps rebuild --root image cps://canopa/demo/hello@1.0.0-0
```

See [Rebuild or customize a package](../client/system.md#rebuild-or-customize-a-package).
On a build worker without an image, or to sign the result as an independent
witness, run the steps yourself:

1. **Sync the pinned toolchain catalogs.** Each archived recipe pins the exact
   toolchain catalog digests from the original build. Sync each toolchain cache
   with `--require-catalog` (repeat for multiple pins) and point `toolchain.kdl`
   at those caches:

   ```sh
   cps repo sync --repo /var/lib/cps/build/canopa --tuf-root tuf-root.json \
       --url "$mirror_url" --trust-root canopa.trust.json \
       --index-only --require-catalog "$catalog_sha256"
   ```

2. **Extract inputs, fetch sources and toolchain, rebuild offline, and verify:**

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

`cps repo rebuild-inputs` verifies archived files against the signed catalog and
attestation and extracts the recipe, templates, and attestation.
`cps recipe fetch-toolchain` requires an explicit `--toolchain-config` (ignoring
`CPS_TOOLCHAIN_CONFIG`) and verifies pinned toolchain payloads.

When the publisher archives sources, replace `cps source fetch` with:

```sh
cps source fetch-archived --repo /var/lib/cps/canopa \
    --trust-root canopa.trust.json --cache source-cache cps://canopa/demo/hello@1.0.0-0
```

Pass `--catalog SHA256` to `rebuild-inputs`, `source fetch-archived`, or
`verify-rebuild` to target a historical catalog. See
[Plan builds across recipes](../maintainer/orchestration.md) to compute rebuild
order across dependent packages.

## Keep older toolchains available

A recipe pins the toolchain catalogs it was built with, and a mirror serves only
the current one unless you say otherwise. Pass the catalogs your published
recipes still pin, up to 32, on every deployment:

```sh
cps repo deploy --workspace /srv/cps-signing/tools -o /srv/cps-www/tools \
    --retain-catalog "$catalog_sha256"
```

`cps rebuild` uses only catalogs that the publisher's own mirror serves. To keep
more of them off your live mirror, export and sign each one as a dedicated TUF
archive mirror:

```sh
cps repo export --repo toolchain-repo --trust-root tools.trust.json \
    --archive-catalog "$catalog_sha256" --output archive-targets
```

Sign `archive-targets` as its own TUF repository and sync one archive cache per
pin on rebuilders:

```sh
cps repo sync --repo "cache/tools/$catalog_sha256" --tuf-root archive-root.json \
    --url "$archive_url" --trust-root tools.trust.json --index-only \
    --archive-catalog "$catalog_sha256"
```

Archive mirrors carry no live pointer and check the exact pin on sync and every
fetch. Pass `--include-sources` on export to include optional archived sources.

## Verifying a rebuild

- **Inspect an admitted attestation without rebuilding:**

  ```sh
  cps repo attestation --repo /var/lib/cps/canopa \
      --trust-root canopa.trust.json cps://canopa/demo/hello@1.0.0-0
  ```

- **Compare a local rebuild against the signed release:** `cps repo verify-rebuild`
  verifies the recipe, templates, expanded and published manifests (including
  [generated shared-library dependencies](../maintainer/manifests.md#generated-shared-library-dependencies)),
  and every payload byte for byte. For multi-package recipes, verifying any one
  package checks the entire set.
- **Verify a signed witness rebuild:** Build with `--key` on an independent
  worker and pass its provisioned public key to
  `cps repo verify-rebuild --witness-key`. CPS verifies the witness signature
  over the same build statement and confirms the key is distinct from both the
  publisher and the original builders.

## Reproducibility registry

Every catalog shard tracks the reproducibility status of its attested packages:

- `unverified` — published from a single signed run (`cps build --key` without
  `--check-reproducible`), awaiting asynchronous rebuild verification.
- `reproducible` — verified either synchronously at publish time
  (`--check-reproducible` or `--witness`) or asynchronously from a matching
  rebuilt bundle. Once verified, the status is monotonic and cannot be
  downgraded in later catalogs.
- `non-reproducible` — explicitly recorded when a package could not be
  reproduced, with an optional concise `--reason`, without blocking publication
  or dropping provenance.

List packages by status (for example, to drive an asynchronous rebuilder queue),
verify and record a matching rebuild, or mark a non-reproducible build:

```sh
cps repo reproducibility list --repo repo --trust-root canopa.trust.json \
    --status unverified --json
cps repo reproducibility verify --repo repo --key release-private.der \
    --bundle rebuilt cps://canopa/demo/hello@1.0.0-0
cps repo reproducibility mark-non-reproducible --repo repo --key release-private.der \
    --reason "embeds build timestamp" cps://canopa/demo/hello@1.0.0-0
```

For multi-package builds, `verify` and `mark-non-reproducible` update every
sibling package that shares the build's attestation in one signed catalog
update. `verify` can also promote a `non-reproducible` build once reproduced,
and accepts `--witness-key` to record the key digest of a separate builder that
signed the matching rebuild (including adding a witness to a `reproducible`
record that had none).

## Verifying builds on images and workers

Images and build workers can require builder signatures directly. Provision
worker public keys through a channel separate from the package repository;
builder keys must never appear in the publisher's trust root history.

### Configure build trust on a new image or toolchain

Add a `build-trust` block inside a `publisher` block in your image or toolchain
config (`minimum-builders` defaults to `1`; set `require-reproducible=#true` to
require either `identical_runs == 2` or at least two trusted builder signatures),
then pass it to `cps image create --config` (or pass
`cps publisher add --build-trust FILE`):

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

CPS checks every entering or changing package (and every resolved toolchain
package under `--toolchain-config`) against distinct configured builder
signatures covering the exact published manifest and payloads.

### Enable, audit, or revoke build trust on an existing image

Put the policy in a standalone KDL file (relative key paths resolve from that
file's directory), apply it, and audit installed packages:

```kdl
schema-version 1 kind="build-trust"
build-trust minimum-builders=2 {
    builder-key "worker-a.der"
    builder-key "worker-b.der"
}
```

```sh
cps publisher set-build-trust --root image --policy builders.kdl canopa
cps publisher audit-builds --root image canopa
```

When a guarded plan is applied, CPS archives each admitted attestation, catalog
digest, and trust root history inside the image database across boot
environments, so `cps publisher audit-builds` verifies installed packages
offline. By default, `set-build-trust` audits already-installed packages before
saving the policy and archives verified receipts from the repository cache.

> **Warning:** To revoke a compromised builder key immediately—even while the
> repository is offline—run `cps publisher set-build-trust --future-only`, then
> run `cps publisher audit-builds` to identify installed packages that fail the
> new policy.

Changing build trust requires a clean transaction state, applies only to the
named root, invalidates unapplied saved plans, and preserves boot identity.
