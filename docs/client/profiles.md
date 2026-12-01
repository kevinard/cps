# Install or replicate a signed composition

[Documentation](../README.md) · [Clients](README.md)

Use signed release profiles and image locks when you want an image to track a
curated, tested package set or reproduce an exact machine state elsewhere:

- A **[release profile](../concepts.md#release-profiles-and-locks)** is a
  signed, tested package set published by your distribution that an image can
  install and follow across upgrades.
- An **image lock** captures one specific image's exact composition so you can
  clone it onto another machine, online or completely offline.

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

1. Add `release-profile "desktop"` to your image KDL configuration, matching
   the profile's architecture, image-wide facet rules, variants, and publisher
   order.
2. Make sure every companion repository holds the signed catalog pinned by the
   profile (for mirrors, see
   [Synchronizing a signed profile](mirrors.md#synchronizing-a-signed-profile)).
3. Install the profile onto an empty image:

   ```sh
   cps install --root image --profile
   ```

CPS verifies every manifest digest against the signed composition, checks
dependencies, paths, and build trust, marks the profile's root packages
explicit, and saves the applied composition digests in image state.

From then on, the signed base is protected: local `install`, `install --exact`,
`remove`, and `autoremove` keep the protected packages intact (`install
--exact` reconciles only your local additions), signed publishers keep their
membership and order (though you can move their repository paths in place), and
only a signed profile update can replace the protected package set.

## Install a particular release

By default, a new profile image installs the primary publisher's current
catalog. To install a specific historical release instead, pin its primary
signed catalog digest in `image.kdl` (or pass `--bootstrap-catalog SHA256`, and
optionally `--primary-repo PATH`, to `cps image create`):

```kdl
release-profile "desktop" bootstrap-catalog-sha256="0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
```

Keep that primary catalog and its companion catalogs in your local
repositories. When syncing from mirrors, `repo sync-profile --config image.kdl`
requires both the current and bootstrap catalog sets to be advertised as
current or retained TUF targets and validates both compositions before
promoting the current release.

CPS uses the bootstrap pin for image creation, available-package queries, and
`install --profile` (and cache pruning with `--keep-image` retains those
payloads). Once the first `install --profile` commits, the bootstrap pin is
consumed and future updates follow the current signed release.

<details markdown="1">
<summary>More details: reproducible release builds with <code>image-id</code></summary>

To make independent release builds share the same initial identity across saved
plans, offline disk images, and boot entries, pin `image-id` to your release
UUID in `image.kdl`:

```kdl
image-id "a47593c2-e985-42d2-92b6-44c7057e1e96"
```

To produce byte-identical builds, also match the signed bootstrap catalog,
image configuration, canonical repository paths, builder UID and GID, and
`SOURCE_DATE_EPOCH` (plus the same GPT template for disk images). A staged
upgrade always gets a fresh image identity.

</details>

## Update a profile image

Running `cps upgrade` on a profile image reconciles it to the current signed
composition plus your explicitly requested local packages and their
dependencies.

A few things to keep in mind before upgrading:

- Packages dropped from the new profile (and unused by your local packages) are
  removed even if they stay available for manual install. Run
  `cps mark explicit` beforehand if you want to keep a retired default.
- `cps install --exact` reconciles only your local additions while preserving
  the signed base (signed obsoletion rules still apply).
- A profile update stops if the signed set would require a downgrade or
  publisher switch, or if it conflicts with a
  [freeze](configuration.md#freezing-package-versions).
- During a phased rollout, images outside the current cohort stay on their
  current composition and `upgrade --check` reports details under
  `phased_update`. Pass `--force-rollout` to `upgrade` to take the update now.

<details markdown="1">
<summary>More details: saved plans and catalog pinning on profile images</summary>

You can apply profile upgrades directly to an inactive image with `--root`, or
save a plan with `-n --save-plan` and stage it in a boot environment. Because
local requests are tracked separately from signed profile roots:

- Available-package queries and new plans use the primary publisher's current
  catalog and the companion digests it signs.
- Saved plans stay pinned to their original primary catalog and must match its
  signed companion digests; local history keeps those plans usable even after
  the release advances.
- Offline installed-package queries, removal, and repair run purely from
  committed image state.

</details>

## Add local publishers to a profile image

After installing a signed composition, you can layer extra packages from your
own publishers using a
[mirror URL](publishers.md#add-a-publisher-from-an-https-mirror) or local
repository:

```sh
sudo cps publisher add https://packages.example.org/extras/
sudo cps install cps://extras/apps/editor
```

Local publishers always append *after* the signed profile publishers.
`publisher prefer` reorders only within the local group, and `publisher remove`
removes a local publisher once none of its packages remain installed. Local
packages may depend on the protected base, but CPS blocks anything that would
replace a protected manifest or conflict with its files.

On an installed Btrfs system, publisher membership edits use `/etc/cps/image.kdl`
and apply to the running known-good environment. Keep signed publishers and
their mirror definitions in your profile config; CPS refreshes URL-added
publishers independently and combines signed companion pins with each local
publisher's current verified catalog during profile updates. For manually
managed mirrors, run `repo sync --image /` to verify new catalogs against the
installed system.

## Facet rules on profile images

Because a publisher tests a release profile with fixed image-wide facets and
variants, `facet set FACET=...` and `variant set` are refused on a profile
image.

Per-package facet rules (`PACKAGE:FACET=...`) are always allowed for packages
you installed locally, and refused for profile-protected packages (whether
reached directly, by glob, or via `--with-dependencies`) unless the profile
declares `allow-facet-override` covering that facet:

```sh
cps facet set --root image tools/app:devel=true
cps facet set --root image 'library/sqlite:debug.symbols=true'  # needs allow-facet-override
```

CPS re-checks these rules on every plan. If a later profile update starts
protecting a package that one of your per-package rules reaches, the update
stops until you reset that rule. A permitted override changes files inside
protected packages without altering the protected package set itself.

## Provisioning the same composition on another machine

To clone an image's exact package set and configuration onto a new machine,
capture an image lock and replay it when creating the replica:

```sh
cps image lock --root installed > desktop.lock.json
cps image create --root replica --config image.kdl --lock desktop.lock.json
cps install --root replica -y --lock desktop.lock.json
cps image diff installed replica
```

`cps image lock` writes a JSON file (`"format": 1`, `"kind": "image-lock"`)
recording the exact package composition, publisher order and trust root
identities, catalog pins, architecture, image-wide and per-package facet rules,
variants, mediators, and local requests. `image create --lock` initializes
`replica` with a fresh image identity, `install --lock` installs the locked
set, and `image diff` checks that both roots match.

<details markdown="1">
<summary>More details: lock replay requirements</summary>

- Target `image.kdl` supplies repository locations, trust roots, and build
  trust policies. Its architecture, image-wide facet rules, variants, profile
  name, and publisher order (including local publishers) must match the lock.
  You can omit per-package facet rules so the replica adopts the lock's rules,
  or list them identically.
- Keep the pinned signed catalogs and selected payloads in your configured
  repositories or caches. Each target trust root must be no newer than the
  trust root version signing the locked catalog (see
  [Rotation and revocation](publishers.md#rotation-and-revocation)).
- On a profiled image, capture the lock only when the applied base matches the
  archived primary catalog. If a local install advanced that catalog to a newer
  profile composition, apply the profile update first.
- A lock can provision a fresh image from historical catalogs; once
  provisioned, future updates follow normal catalog checkpoints and profile
  policy.

</details>

### Export an offline provisioning bundle

When the target machine has no network access, export the lock together with
every repository object it needs into a self-contained directory (make sure
source caches hold the selected payloads first):

```sh
cps image lock --root installed --export desktop.bundle
cps image create --root replica --config image.kdl --bundle desktop.bundle
cps install --root replica -y --lock desktop.bundle/image.lock.json
```

`--export` copies and verifies all pinned catalogs, manifest indexes, selected
attestations, and payloads, publishing `desktop.bundle` atomically once every
check passes. `image create --bundle` checks the bundle against your target
`image.kdl` (which still provides publisher trust roots and build trust) and
reports any missing or damaged payloads before creating `replica`. Keep
`desktop.bundle` at a stable path if you want offline repair later, or switch
to regular repositories when you are ready to resume updates.
