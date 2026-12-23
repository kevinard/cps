# Publish and retire packages

[Documentation](../README.md) · [Publishers](README.md)

Every CPS repository starts with a signed trust root and grows one signed catalog
at a time. Use `cps publish manifests` for quick local repositories, or switch
to `cps publish bundle` and `cps publish release` when you want signed build
evidence enforced before anything enters the catalog. See
[cps-publish(1)](../reference/man/cps-publish.1) and
[cps-repo(1)](../reference/man/cps-repo.1) for the full option reference.

## On this page

- [Keys and where they live](#keys-and-where-they-live)
- [Create the trust root](#create-the-trust-root)
- [Publish packages](#publish-packages)
  - [Build and publish a kernel livepatch](#build-and-publish-a-kernel-livepatch)
  - [Enable catalog file indexes](#enable-catalog-file-indexes)
  - [Sign with several catalog keys or an external signer](#sign-with-several-catalog-keys-or-an-external-signer)
- [Publishing policy](#publishing-policy)
- [Publish a coordinated release](#publish-a-coordinated-release)
- [Publisher trust root](#publisher-trust-root)
- [Rotate, revoke, and recover keys](#rotate-revoke-and-recover-keys)
- [Withdrawing, obsoleting, and renaming packages](#withdrawing-obsoleting-and-renaming-packages)
- [Signed catalog format](#signed-catalog-format)

## Keys and where they live

CPS separates package authentication from mirror transport. Publisher keys sign
the catalog itself; the mirror's
[TUF](https://theupdateframework.github.io/specification/latest/) keys
authenticate downloads and freshness.

> **Warning:** Keep these two layers strictly separate. A stolen TUF key cannot
> add a package to your catalog, and a stolen catalog key cannot reach mirror
> clients without the TUF `targets`, `snapshot`, and `timestamp` keys.

| Key | Signs | Used for | Keep it |
| --- | --- | --- | --- |
| Publisher **root keys** | Trust root versions | Creating, renewing, rotating, and revoking keys | Offline, with separate holders or air-gapped machines. Never on the signing host. |
| Publisher **catalog keys** | Catalog roots | Every publication, withdrawal, profile refresh, and re-signed catalog | On the signing host, outside the publishing repository and mirror, or in a token or KMS |
| **Builder keys** | Build attestations | Each build | On the build worker (never in the trust root) |
| TUF **root** keys | Mirror `root.json` | Creating and rotating the mirror root | Offline |
| TUF **targets** and `objects-*` keys | Mirror content targets | Each release that changes the catalog | Supplied only for deployments, ideally from a token |
| TUF **snapshot** and **timestamp** keys | Mirror freshness metadata | Releases and routine refreshes | On the signing or refresh host |

Every signing option accepts either a key file or an
[external signer](mirrors.md#external-signer-protocol), so any key can live in a
PKCS#11 token, HSM, or cloud KMS (see
[signed evidence](../maintainer/builds.md#building-and-publishing-with-signed-evidence)
and [release keys](mirrors.md#release-keys-and-external-signers)).

## Create the trust root

CPS refuses to publish into a repository without a trust root. Trust root
versions expire after one year by default (override with `--expires`).

### A single-key repository

For local testing, one ML-DSA-65 key acts as both root key and catalog key:

```sh
umask 077
openssl genpkey -algorithm ML-DSA-65 -outform DER -out private.der
cps repo trust init --repo repo --publisher canopa --key private.der
```

This writes `repo/trust/1.json` and prints the key's SHA-256 fingerprint.

### A threshold trust root

In production, keep offline root keys separate from online catalog keys and
require multiple signers (for example, 2-of-3 root keys and 2-of-2 catalog
keys). Each holder generates an ML-DSA-65 key on their own machine and shares only
the `.pub` file:

```sh
umask 077
openssl genpkey -algorithm ML-DSA-65 -outform DER -out root-a.der
openssl pkey -inform DER -in root-a.der -pubout -outform DER -out root-a.pub
```

Draft version 1 on the publishing host, collect detached signatures from a root
threshold, and commit:

```sh
cps repo trust draft --repo repo --publisher canopa \
    --root-key root-a.pub --root-key root-b.pub --root-key root-c.pub --root-threshold 2 \
    --catalog-key catalog-a.pub --catalog-key catalog-b.pub --catalog-threshold 2 \
    --output trust-1.draft
cps repo trust sign --draft trust-1.draft --key root-a.der --output root-a.sig
cps repo trust sign --draft trust-1.draft --key root-b.der --output root-b.sig
cps repo trust commit --repo repo --draft trust-1.draft --signature root-a.sig --signature root-b.sig
```

Deliver `repo/trust/1.json` through your client provisioning channel and publish
the root key fingerprints separately. Clients inspect fingerprints with
`cps repo trust show` and pin them with `cps publisher add --expect-root-key`
([Pinned trust roots](../client/publishers.md#pinned-trust-roots)).

## Publish packages

In a local repository without a publish policy, publish one or more manifests
sharing a prototype tree in a single atomic catalog update:

```sh
cps publish manifests --repo repo --proto proto --key private.der manifests/*.kdl
```

CPS validates every manifest, stores payloads and updated shards, and advances
`repo/current` only if the whole batch succeeds, rejecting any action under
`var` ([packages never ship `var`](../maintainer/manifests.md#packages-never-ship-var-declare-it-with-tmpfilesd-and-sysusersd))
or `usr/lib/sysimage/cps`. For a protected repository, install your
[publishing policy](#publishing-policy) before the first publication; to serve
packages over HTTPS, [export and sign a mirror](mirrors.md).

### Build and publish a kernel livepatch

A livepatch targets one exact deployed x86-64 kernel build. Start from a fresh
copy of that release's configured kernel build tree (`CONFIG_LIVEPATCH` and
`CONFIG_KLP_BUILD` enabled, `vmlinux` and `scripts/sign-file` built, and
`patchutils` installed—`klp-build` modifies `--kernel-tree` in place):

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

List patch files in application order (use `-j N` for parallelism). CPS verifies
that the tree's `vmlinux` GNU build ID matches `--vmlinux`, signs the module
with the digest the tree is configured for (`CONFIG_MODULE_SIG_HASH`), and
places it under `usr/lib/livepatch/<kernel-build-id>/`. Each new cumulative
livepatch for the same kernel must include earlier fixes and use a new
`--module` name. When a new package supersedes another one, add an `exclude`
dependency on it; when two packages stack, add a `require` from the later one
to the earlier one. Clients report candidates that relate neither way as
ambiguous.

To keep the module signing key inside an HSM or KMS instead of on disk, pass a
`pkcs11:` URI to `--signing-key` (forwarded directly to `scripts/sign-file`) or
pass `--signer PROGRAM` instead of `--signing-key`. An external signer receives
the unsigned `.ko` bytes on stdin along with `CPS_SIGNER_PROTOCOL=1`,
`CPS_SIGNER_CONTEXT=kernel-module`, `CPS_SIGNER_ALGORITHM=<digest>` (the
tree's `CONFIG_MODULE_SIG_HASH`, such as `sha512`), and
`CPS_SIGNER_CERT=<path>` in its environment, and writes the raw detached
PKCS#7/CMS signature to stdout for `scripts/sign-file -s` to attach. The
certificate's public key tells the signer which key type to use (RSA, ECDSA,
or ML-DSA).

> **Warning:** Keep the kernel module signing key outside both the source tree
> and the published package, and preserve the signed module's exact bytes
> through packaging.

For a [protected repository](#publishing-policy), pass the signed module as a
digest-pinned input to an approved recipe and publish with `cps publish bundle`
or `cps publish release`. See [Apply a livepatch](../client/system.md#apply-a-livepatch).

### Enable catalog file indexes

To speed up [`cps search --file`](../client/queries.md#find-which-package-ships-a-file)
on clients and index-only caches, enable signed per-shard basename indexes:

```sh
cps repo index-files --repo repo --key private.der
```

This publishes a successor catalog with `file_index: true` and basename indexes
under `file-indexes/`. Later publications update affected shard indexes
automatically, and mirror export distributes them alongside the catalog.

### Sign with several catalog keys or an external signer

Every `--key` option (and `CPS_RELEASE_SIGNING_KEY`) accepts a key file (`PATH`
or `file:PATH`) or an external signer (`command:DESCRIPTOR`). Repeat `--key` to
supply the exact catalog threshold from the newest trust root version:

```sh
cps publish manifests --repo repo --proto proto \
    --key command:/etc/cps/signers/catalog-a.signer.kdl \
    --key command:/etc/cps/signers/catalog-b.signer.kdl hello.kdl
```

CPS rejects unlisted keys, verifies every returned signature against the trust
root, and passes `CPS_SIGNER_CONTEXT` (`catalog`, `trust-root`, or
`attestation`) to helpers. See
[External signer protocol](mirrors.md#external-signer-protocol).

## Publishing policy

To require signed build attestations, place `publish-policy.kdl` inside the
repository directory **before your first publication** (relative key and config
paths resolve from that directory):

```kdl
schema-version 1 kind="publish-policy"
publisher "canopa" verify-toolchains=#true minimum-builders=2 {
    builder-key "worker-a-public.der"
    builder-key "worker-b-public.der"
    approve "demo/hello" version="1.0.0-0" sha256="<reviewed recipe SHA-256>" toolchain-config="../review-toolchain.kdl"
}
```

Once active, the repository accepts packages only through `cps publish bundle`
and `cps publish release`, and signs catalog-level protection flags
(`attestations_required`, `toolchains_verified`, `source_archives_required`, and
`profiles_required`) into the catalog so later publications fail if
`publish-policy.kdl` is missing or weakens them.

- **Approvals and ELF checks:** Approve each package version separately (each
  output of a [multi-package recipe](../maintainer/builds.md#building-several-packages-from-one-recipe)
  gets an `approve` entry with the same digest). Publication re-derives
  [ELF library dependencies](../maintainer/manifests.md#generated-shared-library-dependencies)
  (`cap/elf/...`) from stored payloads and requires an identical attested
  manifest digest. Keep bootstrap packages in a separate toolchain repository.
- **Offline toolchain verification (`verify-toolchains=#true`):** Requires
  `toolchain-config` on every approval and checks resolved tools and transitive
  dependencies offline against the signed statement without fetching payloads.
- **Reproducibility gate (`require-reproducible=#true`, default `#false`):**
  Single-run signed builds publish immediately by default and start as
  `unverified` in the [reproducibility registry](rebuilds.md#reproducibility-registry).
  Set `require-reproducible=#true` to require synchronous proof at publish time
  (`--check-reproducible` or at least two distinct builder signatures via
  `--witness`). Unlike the catalog protection flags above, this gate is checked
  locally from `publish-policy.kdl` rather than locked into the catalog root.
- **Multiple independent builders (`minimum-builders=N`, default `1`, max `16`):**
  Build the same pinned recipe on separate workers and pass extra signed
  statements with `--witness`:

```sh
cps publish bundle --repo repo --key private.der --builder-key worker-a-public.der \
    --recipe-sha256 "$reviewed_recipe_sha256" \
    --witness worker-b-public.der=worker-b-build/attestation.json worker-a-build
```

CPS counts distinct authorized keys signing the exact same build statement and
stores all signatures together in the DSSE envelope. See
[Archive and verify build evidence](rebuilds.md) to retain build inputs for
rebuilders.

## Publish a coordinated release

Group bundle publications, withdrawals, obsoletions, and renames into one atomic
catalog update with a `publish-release` file. Set `base-sha256` to the reviewed
digest from `repo/current` (or `"empty"` for a new repository):

```kdl
schema-version 1 kind="publish-release"
release "canopa" base-sha256="<reviewed catalog SHA-256>" {
    bundle "cps://canopa/demo/hello@2.0.0-0" path="hello-build" builder-key="worker-a-public.der" recipe-sha256="<reviewed recipe SHA-256>" {
        witness "worker-b-build/attestation.json" key="worker-b-public.der"
    }
    withdraw "cps://canopa/demo/hello@1.0.0-0"
}
```

```sh
cps publish release --repo repo --key private.der release.kdl
```

> **Warning:** In a `publish-release` file, all `path`, `builder-key`, and
> `witness` paths resolve relative to the release file's directory and must stay
> inside it. Absolute paths and `..` segments are rejected (unlike in
> `publish-policy.kdl`).

Each `bundle` action publishes every package produced by that build together. If
only release profiles changed in `publish-policy.kdl`, set
`refresh-profiles=#true` on the `release` node to publish a profile-only update.
To stage and test a candidate before advancing `repo/current`, run with
`--prepare` and later promote with `--expect-catalog SHA256`. See
[Rehearse and promote releases](release-process.md) and
[Checking release composition](profiles.md#checking-release-composition).

## Publisher trust root

A publisher trust root (`trust/<version>.json`) separates offline root keys from
online catalog keys across both local repositories and HTTPS mirrors. Inspect
any trust root or repository with `cps repo trust show`.

Version 1 is signed by a threshold of its own root keys; its payload SHA-256
(`genesis_sha256`) is the publisher's lasting identity. Every later version must
be signed by the root threshold of **both** the previous and new versions. Each
catalog root embeds up to the newest 16 trust root versions, so clients follow
rotations automatically unless they fall more than 16 versions behind.

> **Warning:** Builder keys do not belong in the trust root. Clients configure
> builder keys in [build trust](rebuilds.md#verifying-builds-on-images-and-workers)
> and publishers in `publish-policy.kdl`, so a compromised root key cannot
> authorize its own builders. CPS rejects any builder key that appears in a
> trust root.

CPS refuses to publish under an expired trust root, and clients reject new
current catalogs signed under one (pinned historical catalogs remain valid).

## Rotate, revoke, and recover keys

Every key change creates a new trust root version. Because clients learn about
trust root updates from catalogs, always follow a rotation or revocation with a
new publication or `cps repo resign`, then deploy the mirror. Omitted flags keep
the previous version's values; `--root-key` and `--catalog-key` replace that
role's entire key list (omitting a key revokes it).

### Rotate or revoke keys

When enough root keys are available on one machine, `cps repo trust rotate`
drafts, signs, and commits the next version in one step:

```sh
# Renew expiry with the same keys
cps repo trust rotate --repo repo --key root-a.der --key root-b.der

# Rotate catalog keys to 2-of-3 (revokes unlisted keys)
cps repo trust rotate --repo repo --key root-a.der --key root-b.der \
    --catalog-key catalog-a.pub --catalog-key catalog-b.pub --catalog-key catalog-c.pub \
    --catalog-threshold 2
```

When root keys live with separate holders or on air-gapped machines, use the
detached `draft` / `sign` / `commit` flow:

```sh
cps repo trust draft --repo repo --catalog-key catalog-a.pub --catalog-key catalog-c.pub --output trust-2.draft
cps repo trust sign --draft trust-2.draft --key root-a.der --output root-a.sig
cps repo trust sign --draft trust-2.draft --key command:/etc/cps/signers/root-b.signer.kdl --output root-b.sig
cps repo trust commit --repo repo --draft trust-2.draft --signature root-a.sig --signature root-b.sig
```

### Re-sign the current catalog

Publish the exact current catalog under the newest trust root version without
changing packages (renew and re-sign well before `expires`):

```sh
cps repo resign --repo repo \
    --key catalog-a.der --key catalog-c.der --base "$(cat repo/current)"
```

### Recover from a compromised key

**Compromised catalog key:** Have root key holders sign a new trust root
replacing the compromised key, run `cps repo resign` with the new catalog keys,
update `CPS_RELEASE_SIGNING_KEY`, deploy the mirror, and refresh client
bootstrap material (mirror discovery serves the newest version as
`trust-root.json`). Reprovision any client that already accepted an
attacker-signed catalog.

**Compromised or lost root key:** If you still hold a root threshold, rotate
immediately to fresh root keys.

> **Warning:** If you lose a root threshold or an attacker obtains one, you must
> create a brand-new trust root and reprovision all clients.

## Withdrawing, obsoleting, and renaming packages

- **Withdraw a single version:** Run `cps repo withdraw --repo repo --key private.der cps://canopa/demo/hello@1.0.0-0`
  (or add `withdraw` to `publish-release.kdl`) and deploy. The signed withdrawal
  permanently blocks reusing that package ID while keeping existing installs and
  pinned plans working (`cps repo withdrawals` inspects active withdrawals).
- **Obsolete a package name:** Add `obsolete "cps://canopa/library/retired@2.0.0-0"`
  (cutoff newer than all published versions) to `publish-release.kdl`. CPS
  withdraws active versions, blocks versions at or below the cutoff, and removes
  the package on upgrade when dependencies allow (`cps repo obsoletions`).
- **Prune withdrawal history:** Bound catalog growth with
  `cps repo prune-withdrawals --repo repo --key private.der --base "$catalog_sha256" --through 120`.
  Pruned withdrawals become compact `retired` records (blocking republishing
  while dropping build evidence; profile-referenced withdrawals and historical
  catalogs stay intact).
- **Rename a package within a publisher:** Publish the successor first (or in
  the same release), update dependents, and add
  `rename "cps://canopa/apps/old-editor@2.0.0-0" to="apps/editor"` to
  `publish-release.kdl`. `cps upgrade` swaps the old package for the successor
  in one transaction, preserving install intent (blocked if frozen or satisfied
  by another publisher).

## Signed catalog format

A catalog consists of a signed **root** at `catalogs/<digest>` committing by
SHA-256 to up to 256 content-addressed **shards** at `catalog-shards/<digest>`
(one per two-hex-digit SHA-256 prefix of package names). The **catalog digest**
used in pins is the SHA-256 of the exact root bytes.

The root envelope is canonical compact JSON (padded standard base64, lowercase
hex, no escapes, signatures sorted by unique key ID):

```json
{"signed":"<base64 of the root payload>","signatures":[{"keyid":"<SHA-256 of the raw public key>","sig":"<lowercase hex signature: 6618 digits for ML-DSA-65, 128 for Ed25519>"}]}
```

Each signature covers `cps signed catalog root v1`, a newline, and the decoded
payload (trust roots use the same envelope with prefix
`cps publisher trust root v1`). A root must carry the exact catalog-threshold
count of valid signatures from distinct catalog keys in the newest trust root in
`trust`.

<details markdown="1">
<summary>Root payload and shard JSON field reference</summary>

**Root payload fields:**

| Field | Meaning |
| --- | --- |
| `format`, `publisher`, `sequence` | `1`, publisher name, and strictly increasing catalog sequence (starting at `1`). |
| `track` | The [release track](tracks.md); absent for `rolling`. Successors keep it. |
| `end_of_life` | The track that replaces this one, once the publisher ends it. Successors keep it. |
| `shards` | Map from two-hex-digit prefix to shard SHA-256 (empty shards omitted). |
| `file_index` | `true` when every shard carries a signed file index. |
| `attestations_required`, `toolchains_verified`, `source_archives_required`, `profiles_required` | Protection flags; once set, successors keep them. |
| `pruned_through` | Signed withdrawal retention cutoff sequence. |
| `renames`, `release_profiles` | Signed renames and composition profiles. |
| `trust` | Newest 16 trust root envelopes, oldest first, ending with the signing version. |

**Shard fields** (`format`: `1`, `publisher`, `prefix`):

| Field | Keyed by | Value |
| --- | --- | --- |
| `entries` | package ID | Active version: `manifest` digest, optional `architecture`/`summary`, and dependency summary (`depends`, `provides`). |
| `attestations` | package ID | Build attestation digest. |
| `build_inputs` | package ID | Archived recipe and reviewed manifest digests, plus `sources_archived`. |
| `reproducibility` | package ID | Recorded reproducibility status (`reproducible` or `non-reproducible`), optional `witness_key`, and optional `reason` (omitted while unverified). |
| `withdrawals` | package ID | Withdrawn entry, its attestation, and withdrawal `sequence`. |
| `retired` | package ID | Pruned withdrawal: `manifest` digest and `withdrawn` sequence. |
| `obsoletions` | package name | Obsoletion cutoff. |
| `file_index` | | Digest of this shard's basename index in `file-indexes/`. |

Dependency summaries duplicate each manifest's dependencies and provided
capabilities (including generated `cap/elf/...` declarations) so the planner
resolves without downloading full manifests; CPS rejects any manifest that
disagrees with its catalog entry.

</details>
