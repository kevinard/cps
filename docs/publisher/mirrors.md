# Export signed catalogs and serve a mirror

[Documentation](../README.md) · [Publishers](README.md)

A mirror serves your exported repository as
[TUF](https://theupdateframework.github.io/specification/latest/) targets.
Publisher keys authenticate package content; the mirror's TUF keys add transport
authentication and freshness so clients catch frozen or replayed mirrors. See
[Keys and where they live](publishing.md#keys-and-where-they-live) and
[cps-repo(1)](../reference/man/cps-repo.1).

## On this page

- [Quick setup](#quick-setup)
  - [Create the publisher](#create-the-publisher)
  - [Serve the origin](#serve-the-origin)
  - [Full replica](#full-replica)
  - [LAN read-through cache](#lan-read-through-cache)
  - [Publish a mirror list](#publish-a-mirror-list)
- [Manual export and signing](#manual-export-and-signing)
- [Sharded targets and delta payloads](#sharded-targets-and-delta-payloads)
- [Serving a basic HTTPS mirror](#serving-a-basic-https-mirror)
  - [Deploying and refreshing](#deploying-and-refreshing)
- [Release keys and external signers](#release-keys-and-external-signers)
  - [Refreshing metadata without the targets key](#refreshing-metadata-without-the-targets-key)
  - [External signer protocol](#external-signer-protocol)
- [Rotating publisher keys on a mirror](#rotating-publisher-keys-on-a-mirror)
- [Rotating a mirror's TUF root](#rotating-a-mirrors-tuf-root)
- [Publishing and verifying signed mirror release notes](#publishing-and-verifying-signed-mirror-release-notes)

## Quick setup

A mirror deployment has three parts: a private workspace on the signing host, an
HTTPS origin serving the signed TUF tree, and optional replicas or LAN caches.
Mirrors hold **no private keys**—every replica and cache serves the exact signed
TUF tree from your origin, and clients verify every byte they download.

### Create the publisher

Bootstrap a private workspace and publish your first package:

```sh
workspace=/var/lib/cps-publish/canopa
cps repo init --publisher canopa --output "$workspace"
cps publish manifests --repo "$workspace/repo" --key "$workspace/keys/catalog.der" \
    --proto proto package.kdl
```

`cps repo init` creates 1-of-1 ML-DSA-65 keys for the publisher root and catalog
(`keys/catalog.der`) and Ed25519 keys for the TUF root (`tuf-root.json`) and
online TUF roles (`keys/tuf/`), with 1-year root lifetimes. For threshold
signers or separate hosts, use the manual workflows below.

> **Warning:** Move `offline/` (both root private keys) off the signing host
> right after setup, and distribute `tuf-root.json` and `repo/trust/1.json` to
> clients through a trusted channel.

### Serve the origin

Create a dedicated web root outside the workspace (writable and on the same
filesystem as its parent), generate the NGINX config, deploy, and enable daily
timestamp refreshes (timestamps expire after 7 days by default):

```sh
origin=/srv/cps/canopa
install -d -m 0755 "$origin"
cps repo nginx-config --host packages.example.org --tls-cert /etc/tls/packages.crt \
    --tls-key /etc/tls/packages.key --web-root "/canopa=$origin" \
    > /etc/nginx/conf.d/packages.example.org.conf
nginx -t && systemctl reload nginx
cps repo deploy --workspace "$workspace" --output "$origin"
systemctl enable --now cps-repo-refresh@canopa.timer
```

Run `cps repo deploy` after every publication. It exports, signs, verifies the
result from the original TUF root like a fresh client, and swaps
`metadata/timestamp.json` last so clients never see a half-written release. Pass
repeated `--web-root PREFIX=DIR` flags to serve multiple publishers on one host.
Override `WORKSPACE` and `WEB_ROOT` for the refresh timer in
`/etc/cps/repositories/<name>.conf` (add a systemd `User=` drop-in if your
signing account is non-root).

> **Warning:** `cps repo deploy` and `cps repo refresh` track reserved and
> published TUF versions in `repo/.tuf-publication.json`. Back it up with your
> repository.

### Full replica

A full replica serves every published file independently if your origin goes
down. Configure NGINX, run the initial sync (from an `https://` URL or absolute
local path), and enable the 15-minute replication timer:

```sh
cps repo nginx-config --host packages-dr.example.org --tls-cert /etc/tls/dr.crt \
    --tls-key /etc/tls/dr.key --web-root /canopa=/srv/cps/canopa \
    > /etc/nginx/conf.d/packages-dr.example.org.conf
cps repo replicate --tuf-root /etc/cps/repositories/canopa.tuf-root.json \
    --output /srv/cps/canopa https://packages.example.org/canopa
```

For systemd, place the original TUF root at
`/etc/cps/repositories/canopa.tuf-root.json`, write
`SOURCE=https://packages.example.org/canopa` in
`/etc/cps/repositories/canopa.conf`, and run
`systemctl enable --now cps-repo-replicate@canopa.timer`.

`cps repo replicate` verifies the full TUF chain and every target digest before
swapping, hard-links unchanged files (caching verified state beside the
replica), repairs damaged served files, and keeps serving its last good release
with a non-zero exit if the origin fails or serves stale/forged metadata.

### LAN read-through cache

A LAN cache needs only NGINX (no CPS binary and no keys):

```sh
cps repo nginx-config --host packages.lan.example.org --tls-cert /etc/tls/lan.crt \
    --tls-key /etc/tls/lan.key --cache-dir /var/cache/nginx/cps \
    --upstream /canopa=https://packages.example.org/canopa --max-size 20g
```

Versioned metadata and targets are cached while `metadata/timestamp.json` and
`publisher.json` pass through uncached. Point LAN clients at the cache first in
their [local mirror list](../client/publishers.md#mirror-lists). Repeat
`--upstream PREFIX=URL` (no trailing slash) to share one cache across
publishers, and pass `--ca-bundle` for a custom upstream CA.

### Publish a mirror list

Put `mirrors.kdl` in your workspace (or pass `--mirror-list FILE` to `deploy` or
`export`) so clients discover public mirrors automatically (up to 64 `https://`
entries; `region` is optional):

```kdl
schema-version 1 kind="mirror-list"
mirror "https://packages.example.org/canopa/" region="eu"
mirror "https://mirror.example.net/canopa/" region="us"
mirror "https://packages-dr.example.org/canopa/"
```

The next deploy signs it as the `mirrors` TUF target. Clients cache it on each
verified sync and merge it with their
[local mirror list](../client/publishers.md#mirror-lists).

## Manual export and signing

When running TUF signing outside `cps repo deploy`, export a flat snapshot and
sign it with `cps repo sign-export`:

```sh
cps repo export --repo repo --trust-root repo/trust/1.json --output release-targets
cps repo sign-export --tuf-root root.json \
    --targets-key keys/targets.pem --snapshot-key keys/snapshot.pem \
    --timestamp-key command:/etc/cps/signers/timestamp.signer.kdl \
    --version 8 --release-expires 2026-12-10T00:00:00Z \
    --timestamp-expires 2026-11-17T00:00:00Z --output signed release-targets
```

Export compresses payloads with Zstandard when smaller (`blobs-SHA256.zst`) and
includes `trust-root.json` (newest trust root version) plus active catalogs,
shards, file indexes, manifests, attestations, and build inputs. Pass
`--retain-catalog SHA256` (up to 32 times, also on `cps repo deploy`) if a primary release profile still
pins an older companion catalog; see [Archive and verify build evidence](rebuilds.md)
for `--include-sources` and `--archive-catalog`.

Always use a `--version` strictly higher than any previously published or
reserved version, and upload `targets/` and versioned `metadata/` **before**
replacing `metadata/timestamp.json`.

## Sharded targets and delta payloads

`sign-export` keeps `current`, `publisher`, `trust-root.json`, `mirrors`, and
`retained` in top-level `targets` and splits all other targets across 16
delegated roles (`objects-0` through `objects-f`) by the first hex digit of the
target name's SHA-256. Every release signs all 16 roles (including empty ones)
and enforces client size limits: **1 MiB** for `root.json` and `timestamp.json`,
and **16 MiB** for `snapshot`, `targets`, and each `objects-*` role.

To publish byte-level upgrade patches alongside full payloads, pass one or more
`--delta-from` baseline catalogs during export:

```sh
cps repo export --repo repo --trust-root repo/trust/1.json \
    --delta-from "$previous_catalog" --output release-targets
```

For files of at least 4096 bytes, CPS emits streaming version 1 patches
(`CPSP1` header, target `payload-delta-v1-<base SHA-256>-<result SHA-256>`)
whenever the patch is smaller than 7/8 of the full file. Clients verify the
reconstructed file against the signed manifest and fall back to the full target
automatically on error.

## Serving a basic HTTPS mirror

`cps repo deploy` and `cps repo refresh` automate export, signing, verification,
and atomic swaps into a static HTTPS web root. Pass `--workspace DIR` to use
`cps repo init` defaults, or pass `--repo`, `--tuf-root`, `--trust-root`,
`--key-dir`, and `--output` explicitly (see
[cps-repo(1)](../reference/man/cps-repo.1) for lifetimes and options).

> **Warning:** Keep publisher keys and all TUF private keys outside the web
> root. CPS refuses a `--key-dir` inside the web root and refuses a web root
> inside the publishing repository.

To create a manual or threshold TUF root offline with
[`tuftool`](https://github.com/awslabs/tough/tree/develop/tuftool) (change
`root` threshold to `2` with three generated keys for a 2-of-3 root):

```sh
umask 077
tuftool root init "$root_json"
tuftool root expire "$root_json" 'in 52 weeks'
for role in root targets snapshot timestamp; do
    tuftool root set-threshold "$root_json" "$role" 1
done
tuftool root gen-rsa-key "$root_json" "$offline_root_key" --role root
for role in targets snapshot timestamp; do
    tuftool root gen-rsa-key "$root_json" "$release_keys/$role.pem" --role "$role"
done
tuftool root sign "$root_json" --key "$offline_root_key"
```

### Deploying and refreshing

```sh
cps repo deploy --repo "$repo" --tuf-root root.json --trust-root repo/trust/1.json \
    --key-dir release-keys --output /srv/cps/canopa
```

In automated pipelines, pass `--catalog SHA256` so `deploy` or `refresh` runs
only if that exact catalog is active. `deploy` writes `publisher.json` (with
the original TUF root and publisher trust root) and swaps
`metadata/timestamp.json` last.

Run `cps repo refresh` daily (via `cps-repo-refresh@NAME.timer` or
`bash ci/release.sh refresh-mirror` in CI) so timestamps stay fresh; see
[Refresh policy for mirror publishers](../client/publishers.md#refresh-policy-for-mirror-publishers).

> **Warning:** Both `deploy` and `refresh` record reserved versions and
> published snapshot/timestamp fingerprints in `repo/.tuf-publication.json`
> (`"format": 1`). Keep it private and backed up—CPS never trusts the web root
> for version state. If lost, restore a backup or deploy once with
> `--initial-version` set above the highest version previously used.

Verify the full mirror stack locally with `bash tests/deploy-mirror.sh`
(requires `tuftool`) and `bash tests/repository-infrastructure.sh`.

## Release keys and external signers

Keep the TUF `root` key strictly offline and isolate online keys by blast
radius:

| Role | Needed for | Compromise allows |
| --- | --- | --- |
| `targets` and `objects-*` | Content-changing releases | Signing mirror targets (packages still require publisher catalog signatures) |
| `snapshot` | Releases and pre-expiry refreshes | Mixing role versions (limited by client rollback checks) |
| `timestamp` | Releases and daily refreshes | Freezing clients until `snapshot` and `targets` expire |

> **Warning:** Keep the `targets` key off the daily refresh host (or in a token
> attached only for deployments). Set `targets` and `snapshot` lifetimes longer
> than your maximum gap between releases—clients reject metadata once `targets`
> expires even if `timestamp` is fresh.

`sign-export` and `refresh-metadata` accept key files (`PATH` or `file:PATH` for
PKCS#8 Ed25519/ECDSA P-256 DER/PEM or RSA PEM) or external signers
(`command:DESCRIPTOR`). Repeat role flags to satisfy multi-signature thresholds,
and pass `--objects-key` / `--objects-threshold` to delegate `objects-*` away
from the default `targets` key.

`deploy` and `refresh` auto-discover keys inside `--key-dir` by filename
(`ROLE.pem`, `ROLE.der`, `ROLE-NAME.pem`, `ROLE-NAME.der`, `ROLE.signer.kdl`, or
`ROLE-NAME.signer.kdl` for `targets`, `snapshot`, `timestamp`, and optional
`objects`). Only keys needed for the current command are read, so a refresh host
can hold only `timestamp`.

A `command:` source points at a KDL signer descriptor (`command` is an absolute
path plus up to 64 fixed arguments run without a shell; `public-key` resolves
relative to the descriptor; `timeout-seconds` defaults to `30`, max `600`):

```kdl
schema-version 1 kind="signer"
command "/usr/local/libexec/cps-kms-sign" "--key" "release/timestamp"
public-key "timestamp.pub"
timeout-seconds 30
```

### Refreshing metadata without the targets key

`cps repo refresh-metadata` signs a fresh `timestamp.json` over the already
published versioned snapshot without the export directory or `targets` key
(add `--snapshot-key` and `--snapshot-expires` when the snapshot also needs
re-signing, and always publish the snapshot before the timestamp):

```sh
cps repo refresh-metadata --tuf-root root.json --snapshot mirror/metadata/7.snapshot.json \
    --timestamp-key command:/etc/cps/signers/timestamp.signer.kdl \
    --version 8 --timestamp-expires 2026-11-17T00:00:00Z --output refreshed
```

`cps repo refresh` automates this for the currently deployed catalog: it verifies
published digests against `.tuf-publication.json`, re-signs `snapshot` when it
would expire within 1 day of the new timestamp, warns when `targets` expires
within 14 days, and fails once `targets` has expired.

### External signer protocol

External signers let a helper script talk to a PKCS#11 token, HSM, or cloud KMS
without linking those libraries into CPS. The same descriptor format works for
TUF roles, publisher root/catalog keys, and builder keys. Use
[`tests/support/openssl-signer.sh`](../../tests/support/openssl-signer.sh) as a
template, and see
[Sign with several catalog keys or an external signer](publishing.md#sign-with-several-catalog-keys-or-an-external-signer).

<details markdown="1">
<summary>External signer protocol v1 specification</summary>

1. **Invocation & environment:** CPS runs the descriptor's command and fixed
   arguments with its own environment plus:
   - `CPS_SIGNER_PROTOCOL=1`
   - `CPS_SIGNER_CONTEXT`: `tuf`, `catalog`, `trust-root`, or `attestation`
   - `CPS_SIGNER_KEY_ID`: TUF key ID, or SHA-256 of the raw CPS public key
   - `CPS_SIGNER_ALGORITHM`: `ml-dsa-65`, `ed25519`, `rsassa-pss-sha256`, or
     `ecdsa-sha2-nistp256`
2. **Input (`stdin`):** Exact message bytes followed by EOF (canonical TUF role
   JSON, or domain prefix + newline + payload for catalogs/trust roots). Sign
   the message itself (RSA uses PSS with SHA-256 and a 32-byte salt; ECDSA
   outputs DER).
3. **Output (`stdout` / `stderr`):** Write only the raw signature bytes (at most
   8192 bytes) to `stdout` and exit `0`; `stderr` is forwarded to the operator.
4. **Failure & timeouts:** Any non-zero exit, signal, invalid/oversized output,
   or timeout (kills the helper's process group) aborts without writing.

Publisher root, catalog, and builder keys must be ML-DSA-65 or Ed25519; TUF
role keys may be Ed25519, RSA, or ECDSA P-256.

</details>

## Rotating publisher keys on a mirror

Publisher key rotations travel inside signed catalogs, so no TUF root change is
needed:

1. Complete the [trust root rotation](publishing.md#rotate-revoke-and-recover-keys)
   and publish a new or re-signed catalog.
2. Run `cps repo deploy`, passing the newest trust root version as
   `--trust-root`.

`deploy` updates `publisher.json` and `trust-root.json` only to a newer version
present in the deployed catalog's history, and existing clients follow the
rotation automatically.

## Rotating a mirror's TUF root

Keep `--tuf-root` pointing at your original bootstrap root for the lifetime of
the mirror:

1. Offline, create a successor root one version higher and cross-sign it with
   enough keys to satisfy **both** the current and new root thresholds
   (`tuftool root sign next-root.json --key ...`, then
   `tuftool root sign next-root.json --cross-sign current-root.json`).
2. Copy `next-root.json` to the signing host, update `--key-dir` if online role
   keys rotated, and run `cps repo deploy --active-tuf-root next-root.json` for
   the deployed catalog.

`deploy` verifies the full chain from `--tuf-root`, keeps every versioned root
file, and swaps the new root right before the new timestamp. Later deploys and
refreshes pick up the newest published root automatically.

## Publishing and verifying signed mirror release notes

After deploying a mirror, publish a signed GitHub Release carrying the mirror
URL, catalog digest, and trust-anchor fingerprints (rerun with the same digest
to retry safely):

```sh
bash ci/publish-release-notes.sh PUBLISHER [DEPLOYED_CATALOG_SHA256]
```

Requires `gh`, `ssh-keygen`, `python3`, `jq`, and environment variables
`CPS_MIRROR_URL`, `CPS_MIRROR_DIR`, `CPS_RELEASE_REPO`, `CPS_MIRROR_TUF_ROOT`,
`CPS_MIRROR_TRUST_ROOT`, `GH_REPO`, `GITHUB_SHA`, GitHub release credentials,
and `CPS_RELEASE_NOTES_SIGNING_KEY` (an Ed25519 OpenSSH private key kept
outside the web root). The script reads the deployed catalog digest from
`$CPS_RELEASE_REPO/.ci-deployed-catalog` (refusing if an explicit
`DEPLOYED_CATALOG_SHA256` differs), verifies `publisher.json`
(`"schema_version": 1`, `"kind": "publisher-bootstrap"`), and tags
`cps-mirror-<CATALOG_SHA256>` with `release-notes.md` and
`release-notes.md.sig`. Test locally with `bash tests/release-notes.sh`.

To verify independently with a trusted `cps-release-notes.pub`:

```sh
printf 'cps-release namespaces="cps-release-notes" %s\n' \
    "$(cat cps-release-notes.pub)" > cps-release-allowed-signers
ssh-keygen -Y verify -f cps-release-allowed-signers -I cps-release \
    -n cps-release-notes -s release-notes.md.sig < release-notes.md
```

Once your trust anchors are distributed, clients can
[configure and sync a mirror](../client/mirrors.md).
