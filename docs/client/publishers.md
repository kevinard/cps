# Configure trusted publishers

[Documentation](../README.md) · [Clients](README.md)

Every package CPS installs comes from a **publisher** that signs its catalog.
Your system already trusts its base distribution publisher; use this guide to
add a third-party HTTPS mirror, prefer a closer mirror, configure an outage
policy, or manage multiple publishers on an image.

## On this page

- [Add a publisher from an HTTPS mirror](#add-a-publisher-from-an-https-mirror)
- [Add, reorder, and remove publishers](#add-reorder-and-remove-publishers)
- [Mirror lists](#mirror-lists)
  - [Rank mirrors](#rank-mirrors)
- [Refresh policy for mirror publishers](#refresh-policy-for-mirror-publishers)
- [Publisher order](#publisher-order)
- [Move publisher repositories](#move-publisher-repositories)
- [Follow a release track](#follow-a-release-track)
- [Pinned trust roots](#pinned-trust-roots)
  - [Rotation and revocation](#rotation-and-revocation)
- [Require build evidence](#require-build-evidence)

## Add a publisher from an HTTPS mirror

On a running system, register a new publisher straight from its mirror URL (the
URL must serve `metadata/` and `targets/` beneath it):

```sh
sudo cps publisher add https://packages.example.org/extras/
sudo cps install cps://extras/apps/editor
```

CPS verifies TUF metadata against `/etc/cps/tuf-root.json` (or `--tuf-root`),
prints the mirror URL, TUF root SHA-256, and trust root details, and prompts
`Trust this publisher? [y/N]`. Once confirmed, CPS pins the trust root and
registers the mirror so `cps upgrade` refreshes it automatically. Caches
default to `repositories/NAME` inside your Btrfs environments directory (pass
`--cache PATH` elsewhere, required with `--root`, and `--build-trust POLICY` to
[require build evidence](#require-build-evidence)).

For unattended provisioning, pass expected root key fingerprints (repeat
`--expect-root-key` for every root key) or supply `--tuf-root` and
`--trust-root` explicitly (see
[cps-publisher(1)](../reference/man/cps-publisher.1)):

```sh
sudo cps publisher add https://packages.example.org/extras/ \
    --expect-root-key 3f2a…e91c
sudo cps publisher add extras --url https://packages.example.org/extras/ \
    --tuf-root /etc/cps/keys/extras-root.json --trust-root /etc/cps/keys/extras.trust.json
```

## Add, reorder, and remove publishers

Inspect configured publishers, change their priority, or remove one (pass
`--root DIR` for an inactive image):

```sh
cps publisher list
sudo cps publisher prefer extras
sudo cps publisher remove extras
cps publisher add --root image --repo /var/lib/cps/extras \
    --trust-root extras.trust.json extras
```

`publisher list` prints publishers in search order (`--json` supported).
`prefer` moves a publisher to the front of its group, and `remove` succeeds
once no installed packages remain from that publisher (at least one publisher
must remain). On a signed release profile image, signed publishers and their
order stay locked; local publishers append after them and `prefer`/`remove`
apply only to the local group (see
[Add local publishers to a profile image](profiles.md#add-local-publishers-to-a-profile-image)).

## Mirror lists

Because CPS verifies every file against the publisher's TUF root and trust
root, failing over between mirrors is always safe. CPS combines candidates from
three places in order:

1. Your local list at `/etc/cps/mirrors/NAME.kdl` (tried first, in file order).
2. The configured source (added URL or `mirror` entry in `image.kdl`).
3. The publisher's signed mirror list, cached automatically on each sync.

To prefer a LAN cache, exclude a slow host, or favor a region, write
`/etc/cps/mirrors/NAME.kdl` (or `IMAGE/etc/cps/mirrors/NAME.kdl` for an offline
image):

```kdl
schema-version 1 kind="mirror-list"
mirror "https://packages.lan.example.org/canopa/"
exclude "https://slow.example.net/canopa/"
region "eu"
signed-mirrors #true
```

For private, air-gapped, or subscription-gated HTTPS mirrors, add a local
`auth` block pointing to absolute paths for a private CA bundle, mTLS client
certificate and key, or a bearer token file (never embedded inline, and ignored
in signed publisher lists):

```kdl
schema-version 1 kind="mirror-list"
mirror "https://packages.internal.example.eu/canopa/"
signed-mirrors #false
auth {
    ca-cert "/etc/cps/pki/ca.pem"
    client-cert "/etc/cps/pki/node.crt"
    client-key "/etc/cps/pki/node.key"
    bearer-token-file "/etc/cps/pki/canopa.token"
}
```

CPS requires `signed-mirrors #false` whenever client credentials (`client-cert`/
`client-key` or `bearer-token-file`) are configured, and skips signed public
mirrors when CLI credentials are active so secrets are never sent to third-party
mirrors (CA-only `ca-cert` configs carry no secrets and keep signed failover).
`client-key` and `bearer-token-file` must be regular files with no group or
world permissions (`chmod 600`), credentials are never exported in locks or
offline bundles, and CPS continues to verify every TUF and publisher signature.
Explicit `cps repo sync` and `cps publisher add` calls accept the same settings
as `--ca-cert`, `--client-cert`, `--client-key`, and `--bearer-token-file`,
resolving relative paths to absolute paths and binding cached credentials to the
mirror's origin across refreshes and same-origin track switches.

Changes take effect on the next operation. Each refresh or fetch tries up to
**five** candidates with independent deadlines, failing over on outages,
timeouts, missing files, or verification/expiry/rollback errors. If every
mirror fails, CPS reports the most serious error class (**verification
failure** before **expiry** before **outage**), which determines whether a
refresh policy may defer.

### Rank mirrors

Test freshness and latency across candidate mirrors (`--json` supported), or
enable the weekly ranking timer:

```sh
sudo cps publisher mirror rank
sudo cps publisher mirror list canopa
sudo systemctl enable --now cps-mirror-rank.timer
```

CPS verifies each mirror's signed `metadata/timestamp.json` against the TUF
root. Current mirrors rank first (fastest first), lagging or unreachable ones
last, while your local list always stays on top. Ranking never contacts mirrors
automatically unless you enable the timer.

## Refresh policy for mirror publishers

By default, `cps upgrade` and `upgrade --check` fail if any mirror-URL
publisher cannot be refreshed. To prevent an optional third-party outage from
blocking base updates, add a `refresh-policy` line to `/etc/cps/image.kdl`:

```kdl
refresh-policy "extras" on-unavailable="defer" max-staleness-hours=72
```

Check refresh age and policy with `cps status` or `cps upgrade --check` (see
[JSON output](../reference/json.md)). `on-unavailable="defer"` applies only to
optional URL-added publishers (never core `image.kdl` or profile publishers)
and skips unreachable, timed-out, or expired mirrors until the earlier of
`max-staleness-hours` (`1`–`8784`) or the cached catalog's trust root expiry.
Tampering **never** defers: invalid signatures, rollbacks, and digest
mismatches always stop the update.

## Publisher order

In `image.kdl`, list `publisher` blocks in your preferred search order:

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
the solver selects the first publisher offering a newly requested package, and
once installed that package sticks to its publisher. Qualify an install with
`cps://extras/apps/editor` to override search order, or to move an installed
package to another publisher, even at a lower version (see [package selectors](queries.md#package-selectors-and-versions)).

## Move publisher repositories

If you relocate local repositories or mirror caches on disk, update them
together in one atomic transaction:

```sh
cps publisher set-repository --root image \
    --repo canopa=/srv/cps/canopa --repo extras=/srv/cps/extras
```

CPS verifies the replacement catalogs against your pinned trust roots and
checkpoints, invalidates outstanding saved plans, and preserves installed
packages and boot identity. Update the paths in your KDL config for future
syncs as well.

## Follow a release track

A publisher can keep several [release tracks](../publisher/tracks.md),
such as `rolling` and a supported release `2027`, each from its own repository
or mirror. An image follows one track per publisher, `rolling` unless
`image.kdl` names another:

```kdl
publisher "canopa" track="2027" {
    repository "/var/lib/cps/canopa-2027"
    trust-root "/etc/cps/keys/canopa.trust.json"
}
```

`cps publisher add` takes `--track` for the same purpose. CPS refuses a
catalog of any other track, even one signed by the publisher, so a mirror
cannot move an image to another track.

To move to another track, point the publisher at a repository, mirror cache,
or mirror of it, then upgrade:

```sh
sudo cps publisher set-track --dry-run canopa 2029 \
    --url https://packages.example.org/canopa-2029/ --tuf-root /etc/cps/keys/canopa-2029-root.json
sudo cps publisher set-track canopa 2029 \
    --url https://packages.example.org/canopa-2029/ --tuf-root /etc/cps/keys/canopa-2029-root.json
sudo cps upgrade
```

`set-track` lists every installed package the new track offers only in an
older version, or not at all, and stops unless you pass `--allow-downgrade`;
an older version usually means the new track lacks a fix. On a profile image
the new track must sign the same profile, and its composition decides those
versions. With `--url`, CPS synchronizes a new mirror cache, by default next
to the old one with the track in its name (`--cache` chooses another). Saved
plans stop applying, installed packages stay as they are until the upgrade,
and the old cache is no longer used. A track's own sequence may be lower than
the one you leave; CPS only requires the trust root history to continue.

When a publisher ends the track you follow, `cps upgrade --check` and
`cps status` name the track to move to.

## Pinned trust roots

Each publisher's [trust root](../publisher/publishing.md#publisher-trust-root)
lists its offline root keys, online catalog keys, signature thresholds, and
expiry date. Inspect a trust root before pinning it:

```sh
cps repo trust show extras.trust.json
```

CPS pins that version when you create an image or add a publisher. Every
catalog carries the newest **16** trust root versions ending with the one that
signed it, and CPS only accepts catalogs whose history continues from your pin
without a gap (each step signed by both old and new root keys). If a pin falls
more than 16 versions behind, provision a newer trust root.

### Rotation and revocation

Routine key rotation happens automatically: applying the next catalog verifies
the chain from your pin and advances it, rejecting older or revoked versions as
rollbacks alongside
[catalog checkpoints](mirrors.md#catalog-checkpoints-and-archived-signatures).
Historical catalogs pinned by a saved plan, lock, or profile still verify as
long as your pinned trust root is no newer than that historical catalog.

If a **catalog key** is compromised, refresh promptly once the publisher
rotates it and re-signs the catalog; if **root keys** are lost or compromised,
reprovision images with the publisher's new trust root. CPS rejects any new
current catalog whose trust root has expired, and once a **cached** trust root
expires, updates fail regardless of refresh policy.

## Require build evidence

A trust root authenticates the catalog, not the workers that built each
package. To require packages to carry signatures from specific build workers,
configure `build-trust` in `image.kdl` or attach a policy to an existing image:

```sh
sudo cps publisher set-build-trust --policy builders.kdl canopa
sudo cps publisher set-build-trust --policy builders.kdl --future-only canopa
cps publisher audit-builds canopa
```

Pass `--future-only` to enforce the policy only on future changes without
blocking on already-installed packages. `audit-builds` checks installed
packages and exits with status `3` if any fail (see
[exit statuses](../reference/exit-status.md) and
[Verifying builds on images and workers](../publisher/rebuilds.md#verifying-builds-on-images-and-workers)).
