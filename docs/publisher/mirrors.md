# Export signed catalogs and serve a mirror

[Documentation](../README.md) · [Publishers](README.md)

A mirror serves your exported repository as
[TUF](https://theupdateframework.github.io/specification/latest/) targets. Your
publisher keys authenticate package content; the mirror's TUF keys add transport
authentication and freshness so clients catch frozen or replayed mirrors. See
[Keys and where they live](publishing.md#keys-and-where-they-live) for how the
two layers fit together.

## On this page

- [Quick setup](#quick-setup)
  - [Create the publisher](#create-the-publisher)
  - [Serve the origin](#serve-the-origin)
  - [Full replica](#full-replica)
  - [LAN read-through cache](#lan-read-through-cache)
  - [Publish a mirror list](#publish-a-mirror-list)
- [Export a release](#export-a-release)
- [Sign the export](#sign-the-export)
- [Sharded targets and delta payloads](#sharded-targets-and-delta-payloads)
  - [Sharded catalog and delegated TUF roles](#sharded-catalog-and-delegated-tuf-roles)
  - [Delta payloads for smaller upgrades](#delta-payloads-for-smaller-upgrades)
- [Serving a basic HTTPS mirror](#serving-a-basic-https-mirror)
  - [Provisioning the TUF root](#provisioning-the-tuf-root)
  - [Deploying and refreshing](#deploying-and-refreshing)
- [Release keys and external signers](#release-keys-and-external-signers)
  - [Key sources and key directory layout](#key-sources-and-key-directory-layout)
  - [Signer descriptor format](#signer-descriptor-format)
  - [Refreshing metadata without the targets key](#refreshing-metadata-without-the-targets-key)
  - [External signer protocol](#external-signer-protocol)
- [Rotating publisher keys on a mirror](#rotating-publisher-keys-on-a-mirror)
- [Rotating a mirror's TUF root](#rotating-a-mirrors-tuf-root)
- [Publishing and verifying signed mirror release notes](#publishing-and-verifying-signed-mirror-release-notes)
  - [Configure and publish release notes](#configure-and-publish-release-notes)
  - [Verify release notes independently](#verify-release-notes-independently)

## Quick setup

A mirror deployment has three parts: a private workspace on the signing host, an
HTTPS origin serving the signed TUF tree, and any number of optional replicas or
LAN caches.

Mirrors hold **no private keys**. Every replica and cache serves the exact
signed TUF tree from your origin, and clients verify every byte they download.
Never generate separate keys for a mirror.

### Create the publisher

Bootstrap a private workspace and publish your first package:

```sh
workspace=/var/lib/cps-publish/canopa
cps repo init --publisher canopa --output "$workspace"
cps publish manifests --repo "$workspace/repo" --key "$workspace/keys/catalog.der" \
    --proto proto package.kdl
```

`cps repo init` creates separate 1-of-1 Ed25519 keys for the publisher root and
catalog, the TUF root, and the four online TUF roles (`targets`, `snapshot`,
`timestamp`, and `objects-*`). Both roots expire after one year. For threshold
signers or keys on separate hosts, use the manual workflows later in this page.

> **Warning:** Right after setup, move `offline/` off the signing host to
> offline storage, and distribute the original `tuf-root.json` and
> `repo/trust/1.json` to clients through a trusted channel.

<details markdown="1">
<summary>Workspace directory layout</summary>

| Path in the workspace | Holds |
| --- | --- |
| `repo/` | The publishing repository and its trust roots, `repo/trust/N.json` |
| `keys/catalog.der` | The catalog key, used for each publication |
| `keys/tuf/` | The online TUF role keys, used by `repo deploy` and `repo refresh` |
| `offline/` | The publisher root key and the TUF root key. Move them to offline storage after setup |
| `tuf-root.json` | The original signed TUF root |
| `publisher` | The publisher name |
| `mirrors.kdl` | Optional: the [public mirror list](#publish-a-mirror-list) to sign for clients |

</details>

### Serve the origin

Create a dedicated web root outside the workspace (on the same filesystem as its
parent and readable by NGINX), generate the NGINX config, and deploy your first
release:

```sh
origin=/srv/cps/canopa
install -d -m 0755 "$origin"
cps repo nginx-config --host packages.example.org --tls-cert /etc/tls/packages.crt \
    --tls-key /etc/tls/packages.key --web-root "/canopa=$origin" \
    > /etc/nginx/conf.d/packages.example.org.conf
nginx -t && systemctl reload nginx
cps repo deploy --workspace "$workspace" --output "$origin"
```

Run `cps repo deploy` after every publication. It exports, signs, verifies the
result from the original root like a fresh client, stages new files beside the
served ones, and swaps `metadata/timestamp.json` last so clients never see a
half-written release.

Next, enable daily timestamp refreshes on the signing host (timestamps expire
after 7 days by default):

```sh
systemctl enable --now cps-repo-refresh@canopa.timer
```

> **Warning:** `cps repo deploy` tracks reserved and published TUF versions in
> `repo/.tuf-publication.json`. Back it up with your repository.

<details markdown="1">
<summary>Hosting multiple publishers and customizing the refresh timer</summary>

- `--web-root PREFIX=DIR` serves the repository under a URL prefix (here
  `https://packages.example.org/canopa/`); omit the prefix to serve at the host
  root. To serve multiple publishers on one hostname, pass repeated `--web-root`
  flags in one `nginx-config` call so the generated server blocks do not
  conflict. The generated config marks versioned files immutable and rejects
  every other path.
- The systemd template runs as root unless you add a drop-in with `User=` set
  to your signing account. It runs
  `cps repo refresh --workspace /var/lib/cps-publish/canopa --output /srv/cps/canopa`;
  override `WORKSPACE` and `WEB_ROOT` in `/etc/cps/repositories/canopa.conf`.
- A refresh needs only the `timestamp` key (plus `snapshot` when the snapshot
  would expire first) and re-signs the currently **deployed** catalog even if a
  newer catalog was published locally. See
  [Deploying and refreshing](#deploying-and-refreshing) for all options.

</details>

### Full replica

A full replica serves every published file even if your origin goes down.
Configure NGINX and run the initial sync (the source can be an `https://` base
URL or an absolute local path):

```sh
cps repo nginx-config --host packages-dr.example.org --tls-cert /etc/tls/dr.crt \
    --tls-key /etc/tls/dr.key --web-root /canopa=/srv/cps/canopa \
    > /etc/nginx/conf.d/packages-dr.example.org.conf
cps repo replicate --tuf-root /etc/cps/repositories/canopa.tuf-root.json \
    --output /srv/cps/canopa https://packages.example.org/canopa
```

To sync every 15 minutes, copy the original TUF root to
`/etc/cps/repositories/canopa.tuf-root.json`, write
`SOURCE=https://packages.example.org/canopa` (plus optional `WEB_ROOT`, default
`/srv/cps/%i`, and `TUF_ROOT`, default `/etc/cps/repositories/%i.tuf-root.json`)
to `/etc/cps/repositories/canopa.conf`, and enable the timer:

```sh
systemctl enable --now cps-repo-replicate@canopa.timer
```

Keep replicas syncing well within the origin's timestamp lifetime. Each run
prints the served timestamp version and expiry.

<details markdown="1">
<summary>How replication verifies, caches, and self-heals</summary>

- `cps repo replicate` verifies the signed `timestamp`, `snapshot`, and
  `targets` chain from the TUF root before copying anything, checking every
  file's signed length and digest. It enforces limits of at most 32 roles and
  512 MiB of metadata, plus the client
  [transfer deadline and throughput floor](../client/mirrors.md#transfer-limits).
- Unchanged files are hard-linked from the previous release. Verified file state
  is cached in `.NAME.replica-verified.json` beside the replica so timestamp
  refreshes skip rehashing unchanged files (any change to device, inode, size,
  mtime, or ctime triggers a rehash).
- Replication keeps the previous release's files for mid-download clients,
  writes world-readable files regardless of umask, flushes the staged tree
  before swapping, and repairs missing or damaged served files even when
  upstream has not changed.
- If the origin is unreachable or serves expired, forged, or older metadata, the
  replica keeps serving its last good release and exits non-zero for monitoring.

</details>

### LAN read-through cache

A LAN cache cuts upstream bandwidth without mirroring the whole repo. The cache
host needs only NGINX (no CPS binary and no keys):

```sh
cps repo nginx-config --host packages.lan.example.org --tls-cert /etc/tls/lan.crt \
    --tls-key /etc/tls/lan.key --cache-dir /var/cache/nginx/cps \
    --upstream /canopa=https://packages.example.org/canopa --max-size 20g
```

Point LAN clients at `https://packages.lan.example.org/canopa/` by listing the
cache first in each client's
[local mirror list](../client/publishers.md#mirror-lists). Repeat
`--upstream PREFIX=URL` (with no trailing slash on `URL`) to cache several
publishers in the same cache directory and `--max-size` budget.

<details markdown="1">
<summary>LAN cache operational details</summary>

- Versioned metadata and targets are cached with concurrent misses merged and
  query strings ignored; `metadata/timestamp.json` and `publisher.json` are
  always forwarded uncached so freshness checks stay live.
- Restrict network access to intended LAN clients, make clients trust the LAN
  TLS certificate, and give NGINX write access to the cache directory.
- Pass `--ca-bundle` if NGINX should verify the upstream against a custom CA
  bundle instead of the system store.

</details>

### Publish a mirror list

Put `mirrors.kdl` inside your workspace (or pass `--mirror-list FILE` to
`cps repo deploy` or `cps repo export`) so clients discover public mirrors
automatically:

```kdl
schema-version 1 kind="mirror-list"
mirror "https://packages.example.org/canopa/" region="eu"
mirror "https://mirror.example.net/canopa/" region="us"
mirror "https://packages-dr.example.org/canopa/"
```

The next deploy signs it as the `mirrors` TUF target. Because the `targets` role
signs the list, a mirror cannot add itself or drop peers. Clients cache the list
on each verified sync and merge it with their own
[mirror list](../client/publishers.md#mirror-lists).

<details markdown="1">
<summary>Mirror list limits</summary>

- Each entry must be an `https://` base URL hosting `metadata/` and `targets/`.
- `region` is optional (up to 32 letters, digits, or hyphens) for client region
  preference.
- Lists hold at most 64 mirrors.

</details>

## Export a release

If you run TUF signing manually instead of using `cps repo deploy`, export a
flat snapshot of your repository to a fresh directory:

```sh
cps repo export --repo repo --trust-root repo/trust/1.json --output release-targets
```

Pass any trust root version present in the current catalog's history to
`--trust-root`. For `--include-sources` and `--archive-catalog`, see
[Archive and verify build evidence](rebuilds.md).

<details markdown="1">
<summary>Export contents, Zstandard compression, and retained companion catalogs</summary>

- The export contains `current`, the signed catalog root, its shards and file
  indexes, manifests, payloads, attestations, archived build inputs of active
  packages, `publisher`, and `trust-root.json` (the newest trust root version in
  the catalog, pinned by URL-added clients).
- Each payload is compressed with Zstandard whenever smaller, emitting
  `blobs-SHA256.zst` or `blobs-SHA256` (named by uncompressed SHA-256). Sync and
  fetch verify the TUF target first, then verify the uncompressed length and
  digest against the signed manifest.
- If a primary release profile still pins an older companion catalog, pass
  `--retain-catalog SHA256` (up to 32 times) when exporting the companion
  mirror. CPS records those digests in a `retained` target; mirror sync checks
  them against the current catalog and caches their objects without rolling back
  the live pointer or replay checkpoint (index-only sync leaves payloads for
  plan-specific fetch). Move primary profiles forward when rolling out fixes.

</details>

## Sign the export

Sign an exported directory as a new TUF release with `cps repo sign-export`:

```sh
cps repo sign-export --tuf-root root.json \
    --targets-key keys/targets.pem --snapshot-key keys/snapshot.pem \
    --timestamp-key command:/etc/cps/signers/timestamp.signer.kdl \
    --version 8 --release-expires 2026-12-10T00:00:00Z \
    --timestamp-expires 2026-11-17T00:00:00Z --output signed release-targets
```

Always pick a `--version` strictly higher than every previously published or
reserved version, and upload `targets/` and versioned `metadata/` **before**
replacing `timestamp.json`. For automated export, signing, version tracking,
and atomic swaps, use `cps repo deploy` (covered below).

<details markdown="1">
<summary>Sign-export layout, options, and alternative TUF tools</summary>

- CPS verifies that every supplied key belongs to its role and meets the root's
  thresholds before signing.
- Output layout: `targets/` (with consistent-snapshot filenames) and `metadata/`
  (root, versioned targets, `objects-*`, snapshot, and `timestamp.json`).
- `--release-expires` sets the targets and snapshot expiry; `--timestamp-expires`
  sets the timestamp expiry.
- Any consistent-snapshot TUF tool (such as
  [`tuftool`](https://github.com/awslabs/tough/tree/develop/tuftool) with
  `--add-targets`) can sign small exports, but large repositories need
  `cps repo sign-export` to shard targets across delegated roles within TUF
  metadata size limits.

</details>

## Sharded targets and delta payloads

### Sharded catalog and delegated TUF roles

Catalog shards are content-addressed targets (`catalog-shards-SHA256`), so
caches download only the shards that changed. `sign-export` keeps `current`,
`publisher`, `trust-root.json`, `mirrors`, and `retained` in the top-level
`targets` role and splits all other targets across 16 delegated roles
(`objects-0` through `objects-f`) by the first hex digit of the target name's
SHA-256.

<details markdown="1">
<summary>Delegated role behavior and metadata size limits</summary>

- Sync fetches missing shards, manifests, attestations, and rebuild metadata in
  bounded parallel batches.
- Every release signs all 16 `objects-*` roles (including empty ones), because
  TUF snapshots cannot drop a previously listed role.
- `sign-export` refuses to emit metadata larger than clients allow:

| Metadata file / role | Maximum size (`sign-export` and clients) |
| --- | --- |
| `root.json`, `timestamp.json` | 1 MiB |
| `snapshot`, top-level `targets`, each `objects-*` delegated role | 16 MiB |

</details>

### Delta payloads for smaller upgrades

Add byte-level patches against previously deployed catalogs by repeating
`--delta-from` during export:

```sh
cps repo export --repo repo --trust-root repo/trust/1.json \
    --delta-from "$previous_catalog" --output release-targets
```

Sign the whole export as usual. During `cps upgrade` or `cps fetch`, CPS applies
the patch against an installed or cached base file whenever it is smaller than
the full target, checks the reconstructed file against the signed manifest, and
falls back to the full target automatically if patching fails.

<details markdown="1">
<summary>Delta generation rules and wire format</summary>

- Export compares new package versions against the newest earlier version of the
  same package and architecture in each baseline catalog.
- For files of at least 4096 bytes, CPS emits a streaming version 1 patch
  (`CPSP1` header, 64-bit offsets and lengths, target name
  `payload-delta-v1-<base SHA-256>-<result SHA-256>`) whenever the patch is
  smaller than 7/8 of the new file size, while keeping full payloads available.

</details>

## Serving a basic HTTPS mirror

`cps repo deploy` exports, signs, verifies, and publishes your current catalog
to a static HTTPS web root, and `cps repo refresh` keeps `timestamp.json` fresh.
Both stage temporary files in the web root's parent directory, so the web root
and its parent must be writable and on the same filesystem.

> **Warning:** Keep your publisher keys and all TUF private keys outside the web
> root. CPS refuses a `--key-dir` inside the web root and refuses a web root
> inside the publishing repository.

Pass `--workspace DIR` to inherit defaults from a
[`cps repo init`](#create-the-publisher) workspace, or pass individual flags
directly.

<details markdown="1">
<summary>All deploy/refresh options and CI environment variables</summary>

| Option | Default in a workspace | Value |
| --- | --- | --- |
| `--repo` | `repo` | The publishing repository |
| `--tuf-root` | `tuf-root.json` | Original signed TUF root, used to bootstrap and verify the rotation chain |
| `--active-tuf-root` | the newest root the web root publishes, else the original root | Current or next signed TUF root, with consistent snapshots enabled |
| `--trust-root` | `repo/trust/1.json` | The publisher [trust root](publishing.md#publisher-trust-root) that clients pin, used to verify the catalog and published in `publisher.json` |
| `--key-dir` | `keys/tuf` | Directory of TUF release key sources, described in [Release keys and external signers](#release-keys-and-external-signers) |
| `--mirror-list` | `mirrors.kdl`, when present | The [public mirror list](#publish-a-mirror-list) to sign. `deploy` only |
| `--output`, `-o` | none | The directory served over HTTPS |

| Option | Default | Value |
| --- | --- | --- |
| `--targets-lifetime` | `30d` | Targets and snapshot lifetime for a deployment |
| `--snapshot-lifetime` | `30d` | Lifetime of a snapshot re-signed by a refresh |
| `--timestamp-lifetime` | `7d` | Timestamp lifetime |
| `--objects-threshold` | 1 | Signatures required on each `objects-*` delegation |
| `--initial-version` | none | Only for recovering a lost publication record, see below |

Lifetimes accept days or hours (such as `90d` or `12h`).

The CI release pipeline in [`ci/release.sh`](release-process.md) wraps these
commands through [`ci/deploy-mirror.sh`](../../ci/deploy-mirror.sh), reading
`CPS_MIRROR_DIR`, `CPS_MIRROR_TUF_ROOT`, `CPS_MIRROR_TUF_ACTIVE_ROOT`,
`CPS_MIRROR_TRUST_ROOT`, `CPS_MIRROR_TUF_KEYS`, `CPS_MIRROR_LIST`,
`CPS_MIRROR_TARGETS_LIFETIME`, `CPS_MIRROR_SNAPSHOT_LIFETIME`,
`CPS_MIRROR_TIMESTAMP_LIFETIME`, `CPS_MIRROR_OBJECTS_THRESHOLD`, and
`CPS_MIRROR_INITIAL_VERSION`.

</details>

### Provisioning the TUF root

For a manual or threshold TUF root, create it on an offline machine with
[`tuftool`](https://github.com/awslabs/tough/tree/develop/tuftool). Set
`root_json`, `offline_root_key`, and `release_keys` to paths outside the web
root.

For a 1-of-1 offline root:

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

<details markdown="1">
<summary>2-of-3 offline TUF root with tuftool</summary>

Set `root_key_a`, `root_key_b`, and `root_key_c` to three unused private key
paths on the offline machine:

```sh
umask 077
tuftool root init "$root_json"
tuftool root expire "$root_json" 'in 52 weeks'
tuftool root set-threshold "$root_json" root 2
for root_key in "$root_key_a" "$root_key_b" "$root_key_c"; do
    tuftool root gen-rsa-key "$root_json" "$root_key" --role root
done
for role in targets snapshot timestamp; do
    tuftool root set-threshold "$root_json" "$role" 1
    tuftool root gen-rsa-key "$root_json" "$release_keys/$role.pem" --role "$role"
done
tuftool root sign "$root_json" --key "$root_key_a" --key "$root_key_b"
```

Store the three root keys separately so any two remain available if one is lost.

</details>

Copy the signed `root.json` and online release keys to the signing host (or put
the online keys behind [external signers](#release-keys-and-external-signers)),
and keep the root signing keys offline.

### Deploying and refreshing

Deploy a release explicitly without a workspace:

```sh
cps repo deploy --repo "$repo" --tuf-root root.json --trust-root repo/trust/1.json \
    --key-dir release-keys --output /srv/cps/canopa
```

In automated pipelines, pass `--catalog SHA256` so `deploy` or `refresh` runs
only if that exact catalog is active. Install the signed TUF root at
`/etc/cps/tuf-root.json` on clients for URL-only registration.

Run `cps repo refresh` daily (for example via `cps-repo-refresh@NAME.timer`) so
clients do not hit expired timestamps. In CI pipelines,
`bash ci/release.sh refresh-mirror` does the same and skips signing while more
than 48 hours remain on the current timestamp. See
[Refresh policy for mirror publishers](../client/publishers.md#refresh-policy-for-mirror-publishers)
for client behavior.

> **Warning:** Both `deploy` and `refresh` reserve TUF versions and record
> published timestamp and snapshot fingerprints in `.tuf-publication.json`
> (`"format": 1`) inside your private publishing repository. Back it up with
> the repository and keep it private to the signing account—CPS never trusts
> the web root for versions or fingerprints.

If `.tuf-publication.json` is lost, restore a trusted backup or deploy once
with `--initial-version` set to the highest version previously published or
reserved (from signing-host logs). A brand-new web root starts at version `1`.

To exercise the full mirror stack locally, run `bash tests/deploy-mirror.sh`
(requires `tuftool`) and `bash tests/repository-infrastructure.sh` (covers
workspaces, replicas, client failover, and mirror ranking).

<details markdown="1">
<summary>What deploy writes and verifies</summary>

- `deploy` verifies the staged release from the original TUF root just as a
  fresh client would, writes `publisher.json` containing the original TUF root
  and publisher trust root, and replaces `metadata/timestamp.json` last.
- The generated NGINX config serves `metadata/timestamp.json` with revalidation
  so clients pick up new releases promptly.
- `refresh` re-signs only the timestamp (plus the snapshot when about to
  expire). See [Refreshing metadata without the targets key](#refreshing-metadata-without-the-targets-key).

</details>

## Release keys and external signers

Keep the TUF `root` key strictly offline, and match each online key's storage to
its blast radius:

| Role | Needed for | Compromise allows |
| --- | --- | --- |
| `targets` and `objects-*` | Each release that changes content | Signing arbitrary mirror targets. CPS still requires the publisher's catalog signatures on packages. |
| `snapshot` | Each release, and a refresh when the snapshot is about to expire | Mixing role versions, which clients' rollback checks limit |
| `timestamp` | Each release and the routine refresh | Freezing clients on old metadata until the snapshot and targets expire |

> **Warning:** Keep the `targets` key off the daily refresh host (or inside a
> hardware token attached only for deployments). Set `targets` and `snapshot`
> lifetimes longer than your maximum gap between releases—clients reject
> metadata once `targets` expires even if `timestamp` is fresh.

### Key sources and key directory layout

`cps repo sign-export` and `cps repo refresh-metadata` accept either a key file
(`PATH` or `file:PATH` for PKCS#8 Ed25519/ECDSA P-256 DER/PEM or RSA PEM) or an
external signer (`command:DESCRIPTOR`) for `--targets-key`, `--snapshot-key`,
and `--timestamp-key`. Repeat role flags to meet multi-signature thresholds.

`cps repo deploy` and `cps repo refresh` auto-discover keys inside `--key-dir`
by filename for each role (`targets`, `snapshot`, `timestamp`, and optionally
`objects`):

- Key files: `ROLE.pem`, `ROLE.der`, `ROLE-NAME.pem`, `ROLE-NAME.der`
- Signer descriptors: `ROLE.signer.kdl`, `ROLE-NAME.signer.kdl`

Only the roles needed by the current command are read, so a refresh host can
hold only `timestamp`.

<details markdown="1">
<summary>Multi-signature thresholds and dedicated objects-* keys</summary>

- Configure multi-signature thresholds in the TUF root using
  `tuftool root set-threshold` and repeated `tuftool root gen-rsa-key`. CPS
  verifies role membership and thresholds before signing and rejects duplicate
  keys.
- By default, the 16 `objects-*` delegations use the first `targets` key with a
  threshold of `1`. Pass `--objects-key` (one or more times) and
  `--objects-threshold N` to delegate them to dedicated keys; because `targets`
  records those keys, changes take effect on the next release.

</details>

### Signer descriptor format

Point a `command:` key source at a KDL descriptor:

```kdl
schema-version 1 kind="signer"
command "/usr/local/libexec/cps-kms-sign" "--key" "release/timestamp"
public-key "timestamp.pub"
timeout-seconds 30
```

`command` is an absolute executable path plus up to 64 fixed arguments, run
directly without a shell (CPS appends no extra arguments). `public-key` resolves
relative to the descriptor (PEM SubjectPublicKeyInfo for RSA/ECDSA P-256/Ed25519,
Ed25519 DER, or TUF hex Ed25519; extract an RSA public key with
`openssl pkey -in timestamp.pem -pubout -out timestamp.pub`). `timeout-seconds`
is optional (`1` to `600`, default `30`).

### Refreshing metadata without the targets key

`cps repo refresh-metadata` signs a fresh `timestamp.json` over the already
published versioned snapshot without needing the export directory or the
`targets` key. Pass `--snapshot-key` and `--snapshot-expires` as well when the
snapshot also needs re-signing:

```sh
cps repo refresh-metadata --tuf-root root.json --snapshot mirror/metadata/7.snapshot.json \
    --timestamp-key command:/etc/cps/signers/timestamp.signer.kdl \
    --version 8 --timestamp-expires 2026-11-17T00:00:00Z --output refreshed
```

The output directory contains `timestamp.json` and, if re-signed,
`VERSION.snapshot.json` (always publish the snapshot before the timestamp).

<details markdown="1">
<summary>Refresh checks and what cps repo refresh automates</summary>

- `refresh-metadata` verifies the snapshot's signatures against the root and
  requires `--version` to be strictly higher than the snapshot's version.
- `cps repo refresh` automates this for the deployed catalog: it finds the
  snapshot from `.tuf-publication.json`, checks published snapshot and role
  digests before signing, automatically re-signs the snapshot when it would
  expire within 1 day of the new timestamp (failing if no snapshot key is
  present), warns when `targets` expires within 14 days, and fails once
  `targets` has expired.
- `refresh` expects the active TUF root to be published already (introduce new
  roots with `cps repo deploy`).

</details>

### External signer protocol

External signers let a small helper script talk to a PKCS#11 token, HSM, or
cloud KMS without linking those libraries into CPS. The same descriptor format
works for TUF roles, publisher root and catalog keys, and builder keys.

Use [`tests/support/openssl-signer.sh`](../../tests/support/openssl-signer.sh)
as a starter template, and see
[Sign with several catalog keys or an external signer](publishing.md#sign-with-several-catalog-keys-or-an-external-signer).

<details markdown="1">
<summary>External signer protocol v1 specification</summary>

1. **Invocation & environment:** CPS runs the descriptor's command and fixed
   arguments with its own environment plus:
   - `CPS_SIGNER_PROTOCOL=1`
   - `CPS_SIGNER_CONTEXT`: `tuf`, `catalog`, `trust-root`, or `attestation`
   - `CPS_SIGNER_KEY_ID`: the TUF key ID, or the SHA-256 of the Ed25519 public
     key otherwise
   - `CPS_SIGNER_ALGORITHM`: `ed25519`, `rsassa-pss-sha256`, or
     `ecdsa-sha2-nistp256`
2. **Input (`stdin`):** Exact message bytes followed by EOF. For TUF this is the
   role's canonical JSON; for catalogs or trust roots it is the domain prefix
   (such as `cps signed catalog root v1` + newline) followed by the payload.
   Sign the message itself (RSA uses PSS with SHA-256 and a 32-byte salt; ECDSA
   outputs DER).
3. **Output (`stdout` / `stderr`):** Write only the raw signature bytes (at most
   2048 bytes) to `stdout` and exit `0`. `stderr` is forwarded to the operator.
4. **Failure & timeouts:** Any non-zero exit, signal, empty/oversized output,
   or invalid signature aborts the operation without writing anything. If
   `timeout-seconds` elapses, CPS kills the helper's process group and fails.

Publisher root, catalog, and builder keys must be Ed25519; TUF role keys may be
Ed25519, RSA, or ECDSA P-256.

</details>

## Rotating publisher keys on a mirror

Publisher key rotations ride inside signed catalogs, so the mirror needs no TUF
root change:

1. Complete the [trust root rotation](publishing.md#rotate-revoke-and-recover-keys)
   and publish a new or re-signed catalog.
2. Run `cps repo deploy` as usual, passing the newest trust root version as
   `--trust-root` so new clients bootstrap from it.

The export's `trust-root.json` target automatically carries the newest version
for URL-added clients, and existing clients follow the rotation seamlessly.

<details markdown="1">
<summary>How deploy validates trust-root updates in publisher.json</summary>

- `cps repo deploy` updates the trust root in `publisher.json` only to a newer
  version present in the deployed catalog's history, and only after publishing
  that catalog's timestamp.
- It rejects older versions, versions outside the catalog's history, or any
  other change to bootstrap material.
- Existing clients pinned to any version in the catalog's history (or the
  version right before it) keep verifying without interruption.

</details>

## Rotating a mirror's TUF root

Keep `--tuf-root` pointing at your original bootstrap root throughout the
lifetime of the mirror. To rotate the TUF root:

1. On your offline signing machine, create a successor root one version higher
   than the current root and cross-sign it with enough keys to meet **both** the
   current and new root thresholds. With `tuftool`, sign `next-root.json` with
   the new root keys first, then run
   `tuftool root sign next-root.json --cross-sign current-root.json`.
2. Copy `next-root.json` to the signing host, pass it as `--active-tuf-root`
   (updating `--key-dir` if you also rotated online role keys), and run
   `cps repo deploy` for the deployed catalog.

Once published, later deploys and refreshes (including the refresh timer) pick
up the newest published root automatically, so you only need `--active-tuf-root`
when introducing a new root.

<details markdown="1">
<summary>Chain verification and threshold details</summary>

- For a 2-of-3 root, the two remaining keys can authorize a successor that
  revokes the third; a key authorized in both roots counts toward both
  thresholds.
- The active root must be either the latest published root or its immediate
  successor.
- `cps repo deploy` verifies the full chain from the bootstrap root, keeps every
  versioned root file, and writes the new root right before the new timestamp
  (since the new root may revoke the old timestamp key). Existing clients and
  replicas follow the rotation automatically on their next sync.

</details>

## Publishing and verifying signed mirror release notes

### Configure and publish release notes

After deploying a mirror, you can publish a signed GitHub Release containing the
mirror URL, catalog digest, and trust-anchor fingerprints:

```sh
bash ci/publish-release-notes.sh PUBLISHER DEPLOYED_CATALOG_SHA256
```

Rerun with the same catalog digest to retry safely. Test the workflow locally
with `bash tests/release-notes.sh` (uses a disposable key and local GitHub CLI
fixture).

<details markdown="1">
<summary>Signing host prerequisites and release asset format</summary>

- Install `gh`, `ssh-keygen`, `python3`, and `jq` on the signing host.
- Configure `CPS_MIRROR_URL`, your mirror paths, `GH_REPO`, `GITHUB_SHA` (the
  reviewed release commit), GitHub credentials scoped to publishing releases,
  and `CPS_RELEASE_NOTES_SIGNING_KEY` (an Ed25519 OpenSSH private key kept
  outside the HTTPS directory beside the TUF root and publisher trust root).
- The script checks `publisher.json` (`"schema_version": 1`,
  `"kind": "publisher-bootstrap"`) against your trusted TUF root and publisher
  trust root, then publishes a GitHub Release tagged
  `cps-mirror-<CATALOG_SHA256>` with `release-notes.md` and
  `release-notes.md.sig`.
- The signed notes list the publisher, mirror URL, catalog digest, SHA-256
  fingerprints of the TUF root and trust root files, and every root key
  fingerprint for `cps publisher add --expect-root-key`.

</details>

### Verify release notes independently

Put the notes signer's public key in `cps-release-notes.pub` (obtained through a
trusted channel), download both release assets, and verify with `ssh-keygen`:

```sh
printf 'cps-release namespaces="cps-release-notes" %s\n' \
    "$(cat cps-release-notes.pub)" > cps-release-allowed-signers
ssh-keygen -Y verify -f cps-release-allowed-signers -I cps-release \
    -n cps-release-notes -s release-notes.md.sig < release-notes.md
```

Once your trust anchors are distributed, clients can
[configure and sync a mirror](../client/mirrors.md).
