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
- [Keep a separately approved package out of profile upgrades](#keep-a-separately-approved-package-out-of-profile-upgrades)
- [Compare a release with an approved composition](#compare-a-release-with-an-approved-composition)
- [Add local publishers to a profile image](#add-local-publishers-to-a-profile-image)
- [Facet rules on profile images](#facet-rules-on-profile-images)
- [Provisioning the same composition on another machine](#provisioning-the-same-composition-on-another-machine)
  - [Export an offline provisioning bundle](#export-an-offline-provisioning-bundle)

## Images that follow a signed release profile

To set up an image that follows a release profile from your primary publisher:

1. Add `release-profile "desktop"` to `image.kdl`, matching the profile's
   architecture, image-wide facets, and publisher order.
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

Every request but `cps upgrade` follows the primary publisher's newer
publications while they keep the applied release and every installed package,
such as one that only adds packages or withdraws ones you have not installed.
Otherwise those requests read the signed publishers' catalogs that the image
archived when it applied the release, as a freeze keeps a build, until
`cps upgrade` applies the newer one. Withdrawals in the newer catalogs still
apply, and a saved plan pins the catalogs whose withdrawals it honored. Other
publishers still offer their newest packages, and `cps image lock` keeps
describing the applied release.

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
  composition (`upgrade --check` reports `phased_update` and a `deferred`
  release); pass
  `--force-rollout` to `upgrade` to take the update immediately.

## Keep a separately approved package out of profile upgrades

A profile upgrade also upgrades your explicitly installed packages and their
dependencies, whichever publisher they come from, and a targeted install can
change more than the package you name. When a package follows its own
approval, such as a management agent from another publisher, freeze it:

```sh
cps install --root image cps://fleet/fleet/agent
cps freeze --root image --reason "approved separately" fleet/agent
```

A profile upgrade then keeps the frozen version, or stops before changing
anything when the new composition conflicts with it. To upgrade the package
alone, lift the freeze, save and check the plan, apply it, and freeze again:

```sh
cps unfreeze --root image fleet/agent
cps install --root image -n --save-plan agent.json fleet/agent@2.0.0-0
jq '[.request.kind, (.package_changes[] | .name)]' agent.json
cps apply --root image agent.json
cps freeze --root image --reason "approved separately" fleet/agent
```

Check both plans with the [saved plan fields](images.md#save-review-and-apply-a-plan):

- A profile upgrade has `request.kind` `update_profile`, and the frozen
  package is absent from `package_changes`, so `selected` keeps its build.
- A targeted install has `request.kind` `install`, and `package_changes`
  lists the requested package and any dependencies it adds. It cannot change
  a package the signed profile protects; a dependency that would need one
  fails when planning.

The installed package stays with its publisher, so another publisher's
build of the same name replaces it only after `cps remove`. `cps apply`
refuses a plan made before another change committed (`stale plan for
revision N`). Between `unfreeze` and `freeze`, an upgrade can also move the
package, so run the three steps together.

## Compare a release with an approved composition

Tools that approve an exact composition before hosts apply it, such as a CI
job or a fleet scheduler, read the release identity CPS reports in three
places:

| Where | What it describes |
| --- | --- |
| `cps status --json`, `release` | The signed release the image has applied |
| `cps upgrade --check --json`, `release` | The current signed release an upgrade would apply, with `eligibility` |
| A saved plan, `release` | The signed release the plan applies, present only when the plan changes the identity |

`release.identity` is a SHA-256 over the profile's signed constraints
together with the publisher, track and profile name: architecture, facets,
roots, the exact manifest digest of every package, companion
catalog pins and the shared-library gate. The rollout percentage and
advisories are left out, so [widening a rollout](../publisher/profiles.md#phased-profile-updates)
keeps the identity while `release.publication` records the new primary
catalog digest, sequence and percentage. Any changed root, build or companion
pin is a new identity. `eligibility` is `installed` when the image already
records the target identity, `deferred` when the image is outside the
target's rollout, and `eligible` otherwise.

A tool that authorizes compositions compares `release.identity` (or the
fields beside it) with what it approved, and decides itself whether a new
publication of an approved identity is acceptable. For example:

```sh
cps upgrade --root image -n --save-plan upgrade.json
jq -r '.release.identity // "unchanged"' upgrade.json
cps apply --root image upgrade.json
```

`cps apply` plans the request again and refuses a plan whose `release`, or
anything else, differs from the verified result, and the usual freshness,
withdrawal and rollout checks still run. A plan saved with `--force-rollout`
records the override in `force_phased_update`, and without it `cps apply`
checks the rollout again. See
[JSON output](../reference/json.md#release-identity) for every field.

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
profile updates. For manually managed mirrors, run `repo sync --root /` to
verify new catalogs against the installed system.

## Facet rules on profile images

Because a release profile is tested with fixed image-wide settings, image-wide
`facet set FACET=...` is refused on a profile image.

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
trust roots, catalog pins, architecture, facet rules, mediators, and
local requests. `image create --lock` initializes `replica`, `install --lock`
installs the locked set, and `image diff` verifies they match.

A locked image takes its image ID from the lock, so composing a lock twice
records the same state, and every image composed from it shares one ID until it
stages its first boot environment. `cps image disk` also uses the ID as the
filesystem UUID. To tell copies apart, such as two disks attached to one
machine or two roots on one EFI System Partition, set a different
`image-id "UUID"` in each `image.kdl`.

For a byte-identical root, also export the same `SOURCE_DATE_EPOCH` to both
composes: `systemd-sysusers` dates new accounts in `/etc/shadow` from it.

Target `image.kdl` must match the lock's architecture, image-wide facets,
profile name, and publisher order (per-package facet rules can be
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
