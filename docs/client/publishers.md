# Configure trusted publishers

[Documentation](../README.md) · [Clients](README.md)

Every package CPS installs comes from a **publisher** that signs its catalog.
Your system already trusts its base distribution publisher; use this guide when
you want to add a third-party HTTPS mirror, prefer a closer mirror, handle an
outage policy, or configure multiple publishers on an image.

## On this page

- [Add a publisher from an HTTPS mirror](#add-a-publisher-from-an-https-mirror)
  - [Unattended and pre-pinned provisioning](#unattended-and-pre-pinned-provisioning)
- [Add, reorder, and remove publishers](#add-reorder-and-remove-publishers)
- [Mirror lists](#mirror-lists)
  - [Rank mirrors](#rank-mirrors)
- [Refresh policy for mirror publishers](#refresh-policy-for-mirror-publishers)
- [Publisher order](#publisher-order)
- [Move publisher repositories](#move-publisher-repositories)
- [Pinned trust roots](#pinned-trust-roots)
  - [Rotation and revocation](#rotation-and-revocation)
  - [Recovery after a key compromise](#recovery-after-a-key-compromise)
  - [Expiry](#expiry)
- [Require build evidence](#require-build-evidence)

## Add a publisher from an HTTPS mirror

On a running system, register a new publisher straight from its mirror URL (the
URL must serve `metadata/` and `targets/` beneath it):

```sh
sudo cps publisher add https://packages.example.org/extras/
sudo cps install cps://extras/apps/editor
```

CPS verifies the mirror's TUF metadata against `/etc/cps/tuf-root.json` (pass
`--tuf-root PATH` to use another locally trusted root), fetches the publisher
name and newest trust root, and prints the mirror URL, TUF root SHA-256, and
trust root version, expiry, and key fingerprints before asking
`Trust this publisher? [y/N]`. Once you confirm, CPS checks the catalog
signatures, pins that trust root, and registers the mirror so `cps upgrade`
keeps it fresh.

By default, mirror caches live under `repositories/NAME` inside your configured
Btrfs environments directory so they persist across boots. Pass `--cache PATH`
to use another location (required when adding a mirror publisher to an offline
image with `--root`), and `--build-trust POLICY` to
[require build evidence](#require-build-evidence) from the start.

### Unattended and pre-pinned provisioning

In scripts or automated provisioning, skip the interactive prompt by passing
the publisher's expected root key fingerprints (from an independent channel;
repeat `--expect-root-key` for every root key so CPS requires an exact match):

```sh
sudo cps publisher add https://packages.example.org/extras/ \
    --expect-root-key 3f2a…e91c
```

Or supply both trust files explicitly:

```sh
sudo cps publisher add extras --url https://packages.example.org/extras/ \
    --tuf-root /etc/cps/keys/extras-root.json \
    --trust-root /etc/cps/keys/extras.trust.json
```

## Add, reorder, and remove publishers

Inspect configured publishers, change their priority, or remove one you no
longer use (add `--root DIR` for an inactive image instead of `/`):

```sh
cps publisher list
sudo cps publisher prefer extras
sudo cps publisher remove extras
```

To add a local repository directory instead of an HTTPS mirror, pass `--repo`
and `--trust-root`:

```sh
cps publisher add --root image --repo /var/lib/cps/extras \
    --trust-root extras.trust.json extras
```

`publisher list` prints publishers in search order (pass `--json` for scripts).
`add` verifies the signed catalog against `--trust-root` before appending the
publisher, `prefer` moves a publisher to the front of its group, and `remove`
succeeds once no installed packages remain from that publisher (at least one
publisher must remain). Changes stay local to that root, invalidate saved plans
for it, and preserve its boot environment identity.

On a machine following a signed release profile, the profile locks the signed
publishers and their order; local publishers always sit after them, and
`prefer` and `remove` only affect local publishers (see
[Add local publishers to a profile image](profiles.md#add-local-publishers-to-a-profile-image)).

## Mirror lists

Because CPS verifies every downloaded file against the publisher's TUF root and
trust root, mirrors are purely a transport — failing over from one mirror to
another is always safe. CPS combines candidates from three places, in order:

1. Your local list at `/etc/cps/mirrors/NAME.kdl` (always tried first, in file
   order).
2. The configured source (the URL you added, or the `mirror` entry in
   [image configuration](mirrors.md#synchronizing-a-signed-profile)).
3. The publisher's signed mirror list, cached automatically on each sync.

To prefer a LAN cache, exclude a slow host, or favor a geographic region, write
`/etc/cps/mirrors/NAME.kdl` (named after the publisher):

```kdl
schema-version 1 kind="mirror-list"
// Tried first, in this order.
mirror "https://packages.lan.example.org/canopa/"
// Never used.
exclude "https://slow.example.net/canopa/"
// Prefer the publisher's mirrors in these regions.
region "eu"
// Set #false to use only the mirrors above and the configured source.
signed-mirrors #true
```

Changes take effect on the next operation with nothing to re-add. For an
offline image, place the file at `IMAGE/etc/cps/mirrors/NAME.kdl` (only
`cps repo sync-profile` without `--image` reads `mirrors/NAME.kdl` beside the
config file).

<details markdown="1">
<summary>How mirror failover and failure classes work</summary>

- Each refresh, sync, or payload fetch tries up to **five** candidate mirrors
  in order, giving each its own transfer deadline so one stalled mirror never
  blocks the next.
- CPS moves to the next candidate on an outage, timeout, missing file, or a
  signature, digest, expiry, or rollback failure. A current catalog signed
  under an expired trust root counts as an expiry (a lagging replica can serve
  one briefly after a rotation), and a mirror behind the newest release CPS
  has seen fails as a rollback.
- If **every** mirror fails, CPS reports the most serious class:
  **verification failure** before **expiry**, and **expiry** before **outage**.
  A lagging mirror counts as an outage when another mirror failed for another
  reason, while every mirror serving older metadata reports a rollback. That
  class determines whether a
  [refresh policy](#refresh-policy-for-mirror-publishers) may defer.

</details>

### Rank mirrors

Test freshness and latency across all candidate mirrors for your publishers:

```sh
sudo cps publisher mirror rank
sudo cps publisher mirror list canopa
```

```text
Publisher canopa (ranked 0 hours ago)
  1. https://packages.lan.example.org/canopa/ [local] current, timestamp 412, 3 ms
  2. https://packages.example.org/canopa/ [signed, eu] current, timestamp 412, 41 ms
  3. https://mirror.example.net/canopa/ [signed, us] behind, timestamp 409, 120 ms
  4. https://slow.example.org/canopa/ [configured] unreachable: …
```

CPS fetches each mirror's signed `metadata/timestamp.json` and verifies it
against the publisher's TUF root (following rotated root histories). Current
mirrors rank first, fastest first; behind, expired, unverifiable, or
unreachable mirrors go last, while your local list always stays at the top. If
one publisher cannot be ranked (such as one never synced), it keeps its old
order, the rest are still ranked, and the command exits with status `1`. Both
commands accept `--json`.

Because ranking contacts every candidate mirror, it runs only when you invoke
it unless you opt in to the weekly timer:

```sh
sudo systemctl enable --now cps-mirror-rank.timer
```

## Refresh policy for mirror publishers

By default, `cps upgrade` and `cps upgrade --check` fail if any mirror-URL
publisher cannot be refreshed, so you never silently fall behind. If you add an
optional third-party publisher and don't want a temporary outage on its mirror
to block base system updates, add a `refresh-policy` line to
`/etc/cps/image.kdl`:

```kdl
refresh-policy "extras" on-unavailable="defer" max-staleness-hours=72
```

Check each publisher's refresh age and policy with `cps status` or
`cps upgrade --check`:

```text
Publisher extras: refreshed 5 hours ago, metadata expires 2026-11-11T00:00:00Z, trust root expires 2027-06-01T00:00:00Z, fail when unavailable
```

<details markdown="1">
<summary>Refresh policy rules and <code>publisher_freshness</code> JSON fields</summary>

- `on-unavailable="defer"` skips the publisher (keeping its installed packages
  at their current versions) on unreachable/slow mirrors, expired metadata, or
  an expired mirror trust root, as long as the last successful refresh is
  within `max-staleness-hours` (`1` to `8784`). Beyond that age, or with no
  prior refresh recorded, the upgrade fails. `on-unavailable="fail"` states
  the strict default explicitly.
- Tampering never defers: invalid signatures, rollbacks, digest or size
  mismatches, and CPS catalog check failures always stop the update.
- Policies apply only to optional URL-added publishers, never to core
  publishers declared in `image.kdl` or a signed release profile.
- A deferred publisher stays usable until the earlier of `max-staleness-hours`
  after its last refresh and the expiry of its cached catalog's trust root;
  beyond that limit, the status line ends with `(stale beyond policy)`.
- In `upgrade --check --json`, each `publisher_freshness` entry includes
  `last_refreshed` (Unix seconds), `age_seconds`, `metadata_expires`,
  `trust_root_expires`, `defer_unavailable_hours`, and `beyond_policy`.

</details>

## Publisher order

When provisioning an image with `image.kdl`, list `publisher` blocks in the
search order you want CPS to follow:

```kdl
schema-version 1 kind="image-config"
publisher "canopa" {
    repository "/var/lib/cps/canopa"
    trust-root "/etc/cps/keys/canopa.trust.json"
}
publisher "extras" {
    repository "/var/lib/cps/extras"
    trust-root "/etc/cps/keys/extras.trust.json"
}
```

Following
[IPS publisher search order and stickiness](https://docs.oracle.com/cd/E53394_01/html/E54739/gijmo.html),
the solver selects the first publisher that offers a newly requested package,
and once installed, that package sticks to its original publisher (remove it
first to switch publishers). Use `cps list --available --all-versions` to see
every publisher's offerings, or qualify a new install with
`cps://extras/apps/editor` (see
[package selectors](queries.md#package-selectors-and-versions)). Every plan
pins one signed catalog per publisher and verifies the exact same set at apply
time.

## Move publisher repositories

If you relocate local repositories or mirror caches to new directories on disk,
update them together in one atomic transaction (repeat `--repo` to move several
at once):

```sh
cps publisher set-repository --root image \
    --repo canopa=/srv/cps/canopa --repo extras=/srv/cps/extras
```

CPS verifies the replacement catalogs against your pinned trust roots and
catalog checkpoints (for signed profiles, validating the primary catalog and
every pinned companion together). Index-only caches work as long as they hold
the required catalogs; payloads download on demand. Relocation invalidates
outstanding saved plans while preserving installed packages, boot identity, and
checkpoints. Update the paths in your KDL config for future syncs as well.

## Pinned trust roots

Each publisher's [trust root](../publisher/publishing.md#publisher-trust-root)
lists its offline root keys, online catalog keys, signature thresholds, and
expiry date. Whenever keys change, the publisher signs a new version, and every
catalog carries the newest **16** versions ending with the one that signed it.

Inspect a trust root file before pinning it with `trust-root` or `--trust-root`:

```sh
cps repo trust show extras.trust.json
```

CPS pins that version when you create an image or add a publisher, and only
accepts catalogs whose history continues from your pin without a gap, with each
step signed by both old and new root keys and the catalog signed by the newest
catalog threshold. If a pin falls more than 16 versions behind the catalog,
provision a newer trust root version.

### Rotation and revocation

Routine key rotation requires no action on your part. The next catalog carries
the new trust root version, CPS verifies the chain from your pin, and applying
that catalog advances your pin automatically. Any catalog signed under an older
version (including with a revoked key) is rejected as a rollback, alongside the
image's [catalog checkpoints](mirrors.md#catalog-checkpoints-and-archived-signatures).

<details markdown="1">
<summary>Historical catalogs in saved plans, locks, and profiles</summary>

Historical catalogs pinned explicitly by a saved plan, image lock, or signed
profile still verify against their own history even if a key was later revoked,
since they were valid when signed and cannot replace a newer current catalog.
Because a pin *newer* than a historical catalog cannot verify it, pin the
oldest trust root version whose catalogs you still need when replaying an image
lock.

</details>

### Recovery after a key compromise

If a publisher's **catalog key** is compromised, the publisher signs a new
trust root version removing it and re-signs its current catalog. Refresh
promptly once announced; after you apply the recovery catalog, CPS rejects
anything signed under the compromised version. Provision new machines with the
newest trust root (or `--expect-root-key`).

If a publisher's **root keys** are lost or threshold-compromised, the publisher
starts a brand-new trust root. CPS rejects catalogs under it as an unrelated
history, so reprovision images with the new trust root as you would for a new
publisher.

### Expiry

CPS rejects any new current catalog whose trust root has expired (pinned
historical catalogs are exempt). If a lagging replica briefly serves a catalog
signed under an expired trust root right after a rotation, mirror failover
tries other mirrors, and an optional publisher with `on-unavailable="defer"`
can defer while its **cached** catalog's trust root is still unexpired and
within `max-staleness-hours`. Once the cached trust root expires, updates fail
regardless of refresh policy.

## Require build evidence

A trust root authenticates the publisher's catalog, not the build workers that
compiled the packages. To require installed packages to carry signatures from
specific build workers, configure `build-trust` in `image.kdl` or attach a
policy to an existing image:

```sh
sudo cps publisher set-build-trust --policy builders.kdl canopa
sudo cps publisher set-build-trust --policy builders.kdl --future-only canopa
cps publisher audit-builds canopa
```

Pass `--future-only` to enforce the policy only on future changes without
blocking on already-installed packages. `audit-builds` checks installed
packages against the policy and exits with status `3` if any fail (see
[exit statuses](../reference/exit-status.md)). For policy syntax, see
[Verifying builds on images and workers](../publisher/rebuilds.md#verifying-builds-on-images-and-workers).
