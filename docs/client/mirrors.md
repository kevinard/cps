# Sync mirrors and maintain caches

[Documentation](../README.md) · [Clients](README.md)

Mirrors distribute a publisher's signed catalogs and package payloads. When CPS
syncs a mirror, it verifies every downloaded object and saves it into a local
repository cache for planning and installing.

> **Note:** On a running system, publishers added with a
> [mirror URL](publishers.md#add-a-publisher-from-an-https-mirror) sync
> automatically during `cps upgrade`. Use this guide when managing caches
> yourself for offline images, custom pipelines, or multi-mirror release
> profiles.

Before syncing any mirror for the first time, obtain two files over a trusted
channel: the mirror's initial **TUF root** (`*-root.json`) and the publisher's
**CPS trust root** (`*.trust.json`).

## On this page

- [Sync a single publisher](#sync-a-single-publisher)
- [Transfer limits](#transfer-limits)
- [Catalog checkpoints and archived signatures](#catalog-checkpoints-and-archived-signatures)
- [Synchronizing a signed profile](#synchronizing-a-signed-profile)
  - [Pre-fetching profile payloads and guarding existing images](#pre-fetching-profile-payloads-and-guarding-existing-images)
- [Fetch payloads for an index-only cache](#fetch-payloads-for-an-index-only-cache)
- [Recover payloads from an archive](#recover-payloads-from-an-archive)
- [Reclaiming mirror cache space](#reclaiming-mirror-cache-space)
  - [Automatic pruning on a Btrfs system](#automatic-pruning-on-a-btrfs-system)
  - [Manual cache pruning](#manual-cache-pruning)

## Sync a single publisher

Populate or update a local cache from a single publisher mirror (HTTPS or local
`file:///`):

```sh
cps repo sync --repo /var/lib/cps/canopa --tuf-root canopa-root.json \
    --url https://packages.example.org/ --trust-root canopa.trust.json
```

Put the cache on a Linux filesystem that supports atomic directory exchange,
outside boot roots (such as the
[`/var` shared by Btrfs environments](../setups/btrfs.md#share-var-between-boot-environments)),
with write permission for the account running sync.

A full sync checks TUF signatures, versions, and expiry, verifies the catalog
against the pinned trust root, and downloads the release. You can then point
`cps image create` or `image.kdl` at `/var/lib/cps/canopa`.

| Flag | Purpose |
| --- | --- |
| `--tuf-root PATH` | The mirror's provisioned TUF root metadata (identifies the repository on every sync; authenticated root rotations and replay state are kept under `.tuf`). |
| `--trust-root PATH` | The publisher's [pinned trust root](publishers.md#pinned-trust-roots), which also identifies the publisher name. |
| `--url URL` | Base URL serving `metadata/` and `targets/`. If they live at separate URLs, pass `--metadata URL` and `--targets URL` instead (each ending with `/`). |
| `--fallback-url URL` | Repeatable (up to four extra base URLs) for failover across mirrors of the same repository, tried in order (see [Mirror lists](publishers.md#mirror-lists)). `repo sync` uses *only* the URLs you pass and ignores mirror lists. |
| `--index-only` | Download catalog metadata, manifests, and build evidence only, leaving package payloads to fetch on demand. |
| `--image PATH` | Open an existing image read-only and verify the candidate catalog against its trust root, checkpoint, and archived catalog before advancing the cache checkpoint (works even on an empty cache; TUF metadata still records progress if the CPS check fails). The image keeps its existing repo paths until an explicit [relocation](publishers.md#move-publisher-repositories). |
| `--require-catalog SHA256` | Require that the mirror's verified catalog matches this exact digest. |

<details markdown="1">
<summary>More details: incremental syncs, failure safety, and size limits</summary>

- Signed catalog roots commit to content-addressed shards, so refreshes
  download only the new root and changed shards. Between releases, publishers
  re-sign only the TUF timestamp, making up-to-date checks fast. When a mirror
  offers a smaller patch against a payload you already have, fetch applies it
  and verifies the full output.
- An interrupted download leaves the previous cache untouched. Re-running sync
  repairs any damaged cache object if the mirror still offers that exact
  digest, and earlier content-addressed objects stay cached for saved plans.
  Once cached, planning and applying work offline.
- Built-in caps limit repository reads to **16 MiB** per signed catalog root,
  **16 MiB** per catalog shard, and **32 MiB** per manifest; payload staging is
  bounded by the signed file length (digest verified before recording); and TUF
  metadata is capped at **1 MiB** for root and timestamp and **16 MiB** for
  snapshot and each targets role.

</details>

## Transfer limits

Because a sync or fetch holds the cache lock while downloading, CPS enforces a
**10-second** connection timeout, a **30-second** read-stall timeout, a
minimum average throughput checked in each **60-second** window, and an overall
deadline so a slow or hostile mirror cannot stall operations indefinitely. A
failed transfer always leaves the previous cache untouched.

On slow links syncing a large release, tune the limits with environment
variables on the command or on the service running `cps upgrade`:

| Variable | Default | Meaning |
| --- | --- | --- |
| `CPS_TRANSFER_DEADLINE_SECONDS` | `14400` (4 hours) | Overall deadline for one sync or fetch (`1` second to `7` days). |
| `CPS_TRANSFER_MIN_BYTES_PER_SECOND` | `4096` | Minimum throughput floor for each download (`0` disables the floor). |

Exceeding either limit counts as an unavailable mirror under a publisher's
[refresh policy](publishers.md#refresh-policy-for-mirror-publishers) (which
stops an upgrade by default).

## Catalog checkpoints and archived signatures

Every image and mirror cache tracks signed catalog checkpoints and archived
signatures to block rollback and equivocation attacks, even offline or after
switching to a brand-new cache.

Because publishers sign the binding between each package and its build evidence
(carried along by mirror export and sync), you can pull a package's build
attestation directly from a synced cache:

```sh
cps repo attestation --repo /var/lib/cps/canopa --trust-root canopa.trust.json \
    cps://canopa/demo/hello@1.0.0-0
```

<details markdown="1">
<summary>More details: image checkpoints, cache replay state, and archived catalogs</summary>

- **Image checkpoints:** Every committed repository-backed transaction saves
  the selected catalog digest, sequence number, and trust root history inside
  the image (each boot environment tracks its own). Future plans, saved-plan
  checks, and available queries reject a lower sequence, a conflicting catalog
  at the same sequence, or a trust root history that drops or alters a known
  version (such as an older catalog signed with a revoked key), even on a fresh
  cache. To provision an older release into a new image, use a
  [signed bootstrap catalog](profiles.md#install-a-particular-release).
- **Cache replay state:** Each publication or withdrawal advances a
  publisher-signed sequence (starting at `1`). Sync records the newest verified
  catalog even if payload downloads later fail, rejects older sequences or
  conflicts even under newer TUF metadata, can retry the same catalog or skip
  sequences, and verifies that each successor preserves package identities,
  build evidence, withdrawals, trust root history, and the build-evidence
  requirement once enabled. On
  [key rotation or revocation](publishers.md#rotation-and-revocation), sync
  verifies the new trust root version from the file you already pass to
  `--trust-root`.
- **Archived signed catalogs:** Each image stores a compressed copy of one
  signed catalog (root and shards) per applied publisher so offline checks
  always work. Replacement catalogs must preserve published manifests,
  withdrawals, obsoletions, and profile safeguards even if the cache lacks the
  old catalog. Offline `verify` checks archived signatures, checkpoints, and
  each installed package's manifest digest (a withdrawal in the archive still
  authenticates a package installed before withdrawal). Resuming checks pending
  archives first, and aborting restores the archives replaced by the pending
  transaction.

</details>

## Synchronizing a signed profile

When a release profile spans multiple publishers and mirrors, sync the primary
catalog and its pinned companions together so every cache agrees on the same
composition.

1. Declare the publishers and one `mirror` entry per publisher in `image.kdl`
   (`root` points to the provisioned TUF root; relative paths resolve from the
   KDL file):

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

   To add a LAN cache or extra mirrors, create a
   [mirror list](publishers.md#mirror-lists) at `/etc/cps/mirrors/NAME.kdl` in
   the image (only `cps repo sync-profile` without `--image` reads
   `mirrors/NAME.kdl` beside the config file).

2. Run the coordinated sync and create the image:

   ```sh
   cps repo sync-profile --config image.kdl --index-only
   cps image create --root image --config image.kdl
   ```

CPS verifies the primary release, requires every companion mirror to advertise
its exact signed pin as current or retained, validates the full composition
(manifests, dependencies, paths, kernel actions, and builder trust, even with
`--index-only`), and prepares all caches before advancing the primary pointer.
If a companion lags or validation fails, clients stay on the previous primary
catalog while replay checkpoints still record newer verified metadata.

> **Important:** The first successful coordinated sync binds the primary cache
> to that profile and its ordered cache directories. Give each profile its own
> primary cache and always update it with `repo sync-profile`. Companion caches
> can advance their own current pointers independently because profile clients
> follow the exact pins in the primary catalog.

### Pre-fetching profile payloads and guarding existing images

Combine `--profile-payloads` and `--image` to download only the files your
profile needs and validate the new release against an installed image before
advancing checkpoints:

```sh
cps repo sync-profile --config image.kdl --profile-payloads --image image
```

`--profile-payloads` fetches the effective payloads selected by the signed
composition (including any bootstrap composition) while leaving unrelated
packages and disabled facets like `debug.symbols` for on-demand fetch. If any
download fails, the primary pointer stays on the previous release. It requires
a recorded signed composition, verifies downloads against the same TUF
snapshots used to stage the catalogs, and plans touching extra packages can
still require `cps fetch`.

`--image /path/to/image` checks the candidate profile against an existing image
before advancing CPS checkpoints. Your KDL config must match the image's
installed profile, architecture, facets, variants, publisher order, and trust
roots; CPS checks each mirror's current catalog and pinned companion catalogs
before promoting.

## Fetch payloads for an index-only cache

Syncing with `--index-only` saves bandwidth and disk space when an image uses
only a slice of a large repository, caching catalogs, manifests, build
evidence, and verified TUF target metadata.

Interactive commands like `cps upgrade --root image` fetch needed payloads
automatically. With a saved plan, fetch them explicitly before applying:

```sh
cps upgrade --root image -n --save-plan upgrade.json
cps fetch --root image upgrade.json
cps apply --root image upgrade.json
```

`cps fetch` revalidates the plan against the image and its pinned catalogs,
refreshes TUF metadata from the endpoints saved by `repo sync` for any missing
or damaged payload, verifies the target, and writes it to the cache without
touching the image or advancing the cache's current catalog. Run `cps fetch`
under the sync account so it can write to the cache. `cps abort --fetch` uses
the same saved endpoints when an [abort](images.md#abort-a-transaction) needs
to restore payloads.

## Recover payloads from an archive

If a live mirror has dropped an older payload needed by a saved plan or repair,
supply a historical archive cache (created earlier with
`repo sync --archive-catalog`) during `cps fetch`:

1. Save the repair or upgrade plan:

   ```sh
   cps repair --root image -n --save-plan repair.json system/kernel
   ```

2. Fetch missing payloads from one or more archives (repeat
   `--archive-cache PUBLISHER=PATH` as needed):

   ```sh
   cps fetch --root image --archive-cache canopa=/var/lib/cps/archive/kernel repair.json
   ```

3. Apply the verified plan:

   ```sh
   cps apply --root image repair.json
   ```

CPS verifies each archive against the image's pinned trust root, takes the
first archive listing the exact manifest, verifies the payloads, and copies
them into your configured cache without changing catalog pointers or the image.
Remaining payloads fall back to the configured mirror, and an archive holding
all needed bytes works completely offline.

> **Tip:** When an archive matches an exact catalog pin in a saved plan,
> `cps fetch` also restores the signed catalog, manifests, build evidence, and
> archived rebuild inputs so you can replay a plan even after rebuilding a
> cache at its configured path (while still validating image revision,
> publisher config, catalog history, and the full plan).

## Reclaiming mirror cache space

Reclaim disk space from old package payloads either automatically on a Btrfs
host or manually on any synced TUF cache. Catalogs, manifests, build evidence,
and replay checkpoints are always kept.

### Automatic pruning on a Btrfs system

Add `keep-cache-versions` to `/etc/cps/image.kdl`:

```kdl
keep-cache-versions 2
```

Whenever a live transaction commits, a staged update registers its boot entry,
or `cps resume` / `cps abort` finishes, CPS prunes the TUF caches used by
registered roots. It keeps cached payloads for the newest `2` cached versions
of each package and target architecture (`0` keeps *only* registered roots'
payloads), and always keeps payloads for every package installed in any
registered root (including fallbacks).

Use `keep-cache-versions` only on caches dedicated to that system's registered
roots. Keep offline images and external saved plans on a separate cache and
prune them manually; omitting `keep-cache-versions` leaves pruning manual.

### Manual cache pruning

Preview which payload files and byte counts will be removed with `-n` before
pruning a synced TUF cache:

```sh
cps repo prune-cache -n --repo /var/lib/cps/canopa \
    --trust-root canopa.trust.json --keep-image current-root --keep-image fallback-root \
    --keep-plan upgrade.json
```

`prune-cache` always keeps payloads referenced by the current catalog and by
catalogs retained when that release was synced. For coordinated profile syncs,
it also keeps the visible profile's registered companion pins (and any
bootstrap pin), even after a standalone companion sync updates the mirror's
retention list; if promotion stopped mid-way, it follows the primary cache's
visible catalog (or keeps both registered selections if the pointer is
unavailable).

Pass retention flags for each cache you prune to protect extra state:

| Flag | What it protects |
| --- | --- |
| `--system-config /etc/cps/image.kdl` | On an installed Btrfs host, discovers every registered root using this cache and locks boot entries and image states while pruning. The preview lists each kept boot entry, its payload count, and any kept profile catalog. |
| `--keep-image PATH` (repeatable) | Keeps payloads needed for offline repair of that root (include fallback roots too). Profiled images also keep the profile's current pin for that cache. |
| `--keep-plan PATH` (repeatable) | Keeps payloads needed to apply that saved plan. |
| `--keep-catalog SHA256` (repeatable) | Keeps payloads for historical catalogs needed by builds or releases. |
| `--keep-lock image.lock.json` | Keeps only the locked packages' payloads for that publisher without retaining the whole pinned catalog (verifies trust root, catalog, and manifest digests first). |
