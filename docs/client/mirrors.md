# Sync mirrors and maintain caches

[Documentation](../README.md) · [Clients](README.md)

Mirrors distribute a publisher's signed catalogs and package payloads. When CPS
syncs a mirror, it verifies every downloaded object and saves it into a local
repository cache for planning and installing.

> **Note:** On a running system, publishers added with a
> [mirror URL](publishers.md#add-a-publisher-from-an-https-mirror) sync
> automatically during `cps upgrade`. Use this guide when managing caches
> yourself for offline images, pipelines, or multi-mirror release profiles.

Before syncing a mirror for the first time, obtain two files over a trusted
channel: the mirror's **TUF root** (`*-root.json`) and the publisher's **CPS
trust root** (`*.trust.json`).

## On this page

- [Sync a single publisher](#sync-a-single-publisher)
- [Transfer limits](#transfer-limits)
- [Catalog checkpoints and archived signatures](#catalog-checkpoints-and-archived-signatures)
- [Synchronizing a signed profile](#synchronizing-a-signed-profile)
- [Fetch payloads for an index-only cache](#fetch-payloads-for-an-index-only-cache)
- [Recover payloads from an archive](#recover-payloads-from-an-archive)
- [Reclaiming mirror cache space](#reclaiming-mirror-cache-space)

## Sync a single publisher

Populate or update a local cache from a publisher mirror (HTTPS or `file:///`):

```sh
cps repo sync --repo /var/lib/cps/canopa --tuf-root canopa-root.json \
    --url https://packages.example.org/ --trust-root canopa.trust.json
```

Place the cache on a Linux filesystem supporting atomic directory exchange,
outside boot roots (such as the
[shared `/var`](../setups/btrfs.md#share-var-between-boot-environments)).
Syncs are incremental — downloading only new catalog shards and smaller payload
deltas when available — and an interrupted download leaves the previous cache
untouched.

| Flag | Purpose |
| --- | --- |
| `--tuf-root PATH` | Mirror's provisioned TUF root metadata (rotations and replay state live under `.tuf`). |
| `--trust-root PATH` | Publisher's [pinned trust root](publishers.md#pinned-trust-roots). |
| `--url URL` | Base URL serving `metadata/` and `targets/` (or pass `--metadata` and `--targets` separately). |
| `--fallback-url URL` | Up to four extra base URLs tried in order (`repo sync` ignores mirror lists). |
| `--index-only` | Download catalogs, manifests, and build evidence only; fetch payloads on demand. |
| `--root IMAGE` | Check the candidate catalog against an existing image before advancing the cache checkpoint. |
| `--require-catalog SHA256` | Require the mirror's verified catalog to match this exact digest. |

See [cps-repo(1)](../reference/man/cps-repo.1) for all sync options.

## Transfer limits

CPS enforces a **10-second** connect timeout, a **30-second** read-stall
timeout, a minimum average throughput per **60-second** window, and an overall
deadline so a stalled mirror cannot hold the cache lock indefinitely. Failed
transfers leave the previous cache untouched and count as unavailable under a
publisher's
[refresh policy](publishers.md#refresh-policy-for-mirror-publishers).

Tune limits on slow links with environment variables:

| Variable | Default | Meaning |
| --- | --- | --- |
| `CPS_TRANSFER_DEADLINE_SECONDS` | `14400` (4 hours) | Overall deadline for one sync, fetch, or `cps source fetch` (`1` s to `7` days). |
| `CPS_TRANSFER_MIN_BYTES_PER_SECOND` | `4096` | Minimum average throughput of all downloads together (`0` disables). |

## Catalog checkpoints and archived signatures

Every image and mirror cache records publisher-signed catalog sequence numbers,
trust root histories, and compressed archived signed catalogs. Even offline or
after switching to a brand-new cache, CPS rejects lower sequences, conflicting
catalogs at the same sequence, or altered trust histories — and offline
`cps verify` checks installed manifests against the archived signatures.

Because mirrors carry signed build evidence alongside catalogs, you can pull a
package's build attestation directly from a synced cache:

```sh
cps repo attestation --repo /var/lib/cps/canopa --trust-root canopa.trust.json \
    cps://canopa/demo/hello@1.0.0-0
```

## Synchronizing a signed profile

When a release profile spans multiple publishers, sync the primary catalog and
its pinned companions together so all caches agree on one composition:

```kdl
schema-version 1 kind="image-config"
release-profile "desktop"
publisher "canopa" {
    repository "/var/lib/cps/desktop"
    trust-root "canopa.trust.json"
}
publisher "runtime" {
    repository "/var/lib/cps/runtime"
    trust-root "runtime.trust.json"
}
mirror "canopa" root="canopa-root.json" metadata="https://packages.example.org/canopa/metadata/" targets="https://packages.example.org/canopa/targets/"
mirror "runtime" root="runtime-root.json" metadata="https://packages.example.org/runtime/metadata/" targets="https://packages.example.org/runtime/targets/"
```

```sh
cps repo sync-profile --config image.kdl --index-only
cps image create --root image --config image.kdl
```

CPS validates every companion pin and the full composition before advancing the
primary pointer; if anything lags or fails, clients remain on the previous
release. Give each profile its own primary cache and always update it with
`repo sync-profile`, because the first sync binds the primary cache to that
profile.

Add `--profile-payloads` to pre-fetch only the payloads selected by the signed
composition (skipping disabled facets like `debug.symbols`), and `--root IMAGE`
to validate the candidate release against an installed image before advancing
checkpoints:

```sh
cps repo sync-profile --config image.kdl --profile-payloads --root image
```

## Fetch payloads for an index-only cache

With an `--index-only` cache, interactive commands like `cps upgrade --root
image` fetch needed payloads automatically. For saved plans, fetch them
explicitly before applying:

```sh
cps upgrade --root image -n --save-plan upgrade.json
cps fetch --root image upgrade.json
cps apply --root image upgrade.json
```

`cps fetch` revalidates the plan, downloads and verifies missing payloads using
the mirror endpoints saved by `repo sync`, and writes them into the cache
without touching the image (`cps abort --fetch` uses the same saved endpoints).
Run `cps fetch` under the account that owns the cache.

## Recover payloads from an archive

If a live mirror has dropped an older payload needed for a saved plan or
repair, point `cps fetch` at a historical archive cache (created earlier with
`repo sync --archive-catalog`; repeatable per publisher):

```sh
cps repair --root image -n --save-plan repair.json system/kernel
cps fetch --root image --archive-cache canopa=/var/lib/cps/archive/kernel repair.json
cps apply --root image repair.json
```

CPS verifies each archive against the image's pinned trust root, copies
verified payloads (and matching catalogs, manifests, and build evidence if
needed) into your configured cache, and falls back to the live mirror only for
bytes the archive does not have.

## Reclaiming mirror cache space

Reclaim space from old package payloads while keeping catalogs, manifests,
build evidence, and replay checkpoints intact.

**Automatic pruning on a Btrfs system:** Add `keep-cache-versions` to
`/etc/cps/image.kdl`:

```kdl
keep-cache-versions 2
```

After every committed live transaction, staged boot registration, `resume`, or
`abort`, CPS prunes TUF caches used by registered roots — keeping the newest
`2` cached versions per package and architecture (`0` keeps *only* registered
roots) plus every payload installed in any registered root (including
fallbacks). Only enable `keep-cache-versions` on caches dedicated to that
host's registered roots; keep offline images and external plans on a separate
cache.

**Manual pruning:** Preview removals with `-n` before pruning any synced cache:

```sh
cps repo prune-cache -n --repo /var/lib/cps/canopa \
    --trust-root canopa.trust.json --keep-root current-root \
    --keep-root fallback-root --keep-plan upgrade.json
```

`prune-cache` always preserves payloads for the current catalog, retained
catalogs, and visible profile companion pins. Pass protection flags for extra
state (see [cps-repo(1)](../reference/man/cps-repo.1)):

- `--config /etc/cps/image.kdl` — protects every registered Btrfs root
  using this cache and locks boot entries while pruning.
- `--keep-root IMAGE` (repeatable) — keeps payloads needed for offline repair
  (include fallback roots too).
- `--keep-plan PATH` / `--keep-catalog SHA256` / `--keep-lock FILE` — keeps
  payloads required by saved plans, historical catalogs, or image locks.
