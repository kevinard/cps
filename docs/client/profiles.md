# Install or replicate a signed composition

[Documentation](../README.md) · [Clients](README.md)

Use signed release profiles and image locks when you want an image to track a
curated, tested package set or reproduce an exact machine state elsewhere:

- A **[release profile](../concepts.md#release-profiles-and-locks)** is a
  signed, tested package set published by your distribution that an image
  installs and follows across upgrades.
- An **image lock** captures one image's exact composition so you can clone it
  onto another machine, online or completely offline.

## On this page

- [Images that follow a signed release profile](#images-that-follow-a-signed-release-profile)
- [Install a particular release](#install-a-particular-release)
- [Update a profile image](#update-a-profile-image)
- [Add local publishers to a profile image](#add-local-publishers-to-a-profile-image)
- [Facet rules on profile images](#facet-rules-on-profile-images)
- [Provisioning the same composition on another machine](#provisioning-the-same-composition-on-another-machine)
  - [Export an offline provisioning bundle](#export-an-offline-provisioning-bundle)

## Images that follow a signed release profile

To set up an image that follows a release profile from your primary publisher:

1. Add `release-profile "desktop"` to `image.kdl`, matching the profile's
   architecture, image-wide facets, variants, and publisher order.
2. Ensure every companion repository holds the signed catalog pinned by the
   profile (see
   [Synchronizing a signed profile](mirrors.md#synchronizing-a-signed-profile)).
3. Install the profile onto an empty image:

   ```sh
   cps install --root image --profile
   ```

CPS verifies every manifest digest against the signed composition and protects
that base going forward: local `install`, `install --exact`, `remove`, and
`autoremove` keep the signed base intact (`install --exact` reconciles only
your local additions), signed publishers keep their membership and order, and
only a signed profile update replaces the protected package set.

## Install a particular release

By default, a new profile image installs the primary publisher's current
catalog. To install a specific historical release instead, pin its primary
signed catalog digest in `image.kdl` (or pass `--bootstrap-catalog SHA256` to
`cps image create`):

```kdl
release-profile "desktop" bootstrap-catalog-sha256="0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
```

Keep that primary catalog and its companions in your repositories (`repo
sync-profile` verifies both current and bootstrap sets). Once the first
`install --profile` commits, the bootstrap pin is consumed and future upgrades
follow the current signed release. For byte-identical release builds, also pin
`image-id "UUID"` in `image.kdl` and match `SOURCE_DATE_EPOCH` (see
[cps-image(1)](../reference/man/cps-image.1)).

## Update a profile image

Running `cps upgrade` on a profile image reconciles it to the current signed
composition plus your explicitly requested local packages and their
dependencies. Keep these rules in mind:

- Packages retired from the new profile (and unused by your local packages) are
  removed; run `cps mark explicit` beforehand if you want to keep one.
- `cps install --exact` reconciles only your local additions while keeping the
  signed base intact.
- A profile update stops if it would require a downgrade, a publisher switch,
  or violate a [freeze](configuration.md#freezing-package-versions).
- During a phased rollout, out-of-cohort images stay on their current
  composition (`upgrade --check` reports `phased_update`); pass
  `--force-rollout` to `upgrade` to take the update immediately.

## Add local publishers to a profile image

After installing a signed composition, you can layer extra packages from your
own publishers via a
[mirror URL](publishers.md#add-a-publisher-from-an-https-mirror) or local
repository:

```sh
sudo cps publisher add https://packages.example.org/extras/
sudo cps install cps://extras/apps/editor
```

Local publishers always append *after* the signed profile publishers.
`publisher prefer` reorders only within the local group, and `publisher remove`
succeeds once none of its packages remain installed. Local packages may depend
on the protected base, but CPS blocks anything that would replace or conflict
with a protected file.

On a Btrfs host, CPS refreshes URL-added publishers independently and combines
signed companion pins with each local publisher's verified catalog during
profile updates. For manually managed mirrors, run `repo sync --image /` to
verify new catalogs against the installed system.

## Facet rules on profile images

Because a release profile is tested with fixed image-wide settings, image-wide
`facet set FACET=...` and `variant set` are refused on a profile image.

Per-package facet rules (`PACKAGE:FACET=...`) work freely on locally installed
packages, but rules touching profile-protected packages (directly, by glob, or
via `--with-dependencies`) are refused unless the profile declares
`allow-facet-override` for that facet:

```sh
cps facet set --root image tools/app:devel=true
cps facet set --root image 'library/sqlite:debug.symbols=true'  # needs allow-facet-override
```

CPS re-checks these rules on every plan. If a future profile update starts
protecting a package matched by one of your rules, the update stops until you
reset that rule.

## Provisioning the same composition on another machine

To clone an image's exact package set and configuration onto a new machine,
capture an image lock and replay it when creating the replica:

```sh
cps image lock --root installed > desktop.lock.json
cps image create --root replica --config image.kdl --lock desktop.lock.json
cps install --root replica -y --lock desktop.lock.json
cps image diff installed replica
```

`cps image lock` records the exact package composition, publisher order and
trust roots, catalog pins, architecture, facet rules, variants, mediators, and
local requests. `image create --lock` initializes `replica` with a fresh image
identity, `install --lock` installs the locked set, and `image diff` verifies
they match.

Target `image.kdl` must match the lock's architecture, image-wide facets,
variants, profile name, and publisher order (per-package facet rules can be
omitted to inherit the lock's), and each target trust root must be no newer
than the trust root signing the locked catalog (see
[Rotation and revocation](publishers.md#rotation-and-revocation)). On a
profiled image, capture the lock only when the applied base matches the
archived primary catalog.

### Export an offline provisioning bundle

When the target machine has no network access, export the lock together with
every repository object it needs into a self-contained directory (ensure source
caches hold the selected payloads first):

```sh
cps image lock --root installed --export desktop.bundle
cps image create --root replica --config image.kdl --bundle desktop.bundle
cps install --root replica -y --lock desktop.bundle/image.lock.json
```

`--export` copies and verifies all pinned catalogs, manifests, attestations,
and payloads atomically. `image create --bundle` checks the bundle against your
target `image.kdl` (which still supplies trust roots and build trust) before
creating `replica`. Keep `desktop.bundle` at a stable path if you want offline
repair later, or switch to regular repositories when ready to resume updates.
