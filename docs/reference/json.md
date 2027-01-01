# JSON output

[Documentation](../README.md) · [CLI reference](README.md)

Commands that list or inspect state accept `--json` and then print one
JSON document on standard output instead of text. Warnings and errors still
go to standard error, and the [exit status](exit-status.md) is the same as
in text mode, so `cps search --json NAME` prints `[]` and exits with 3 when
nothing matches.

| Command | Document |
| --- | --- |
| `list`, `search` | An array of packages: `id`, `name`, `status`, `summary`. `list --frozen` returns an object keyed by package name; `list --intent` returns intent rows (`id`, `name`, `requested`, `profile`); `search --file` returns an array of `{package, path}` |
| `info`, `policy` | One package, or its selection policy across publishers |
| `owner`, `contents`, `deps`, `rdeps` | An array of package IDs or paths |
| `why` | The package's local request, signed profile role, dependents, recommenders, and the dependency path that keeps it installed |
| `verify` | An array of findings, each with `code`, `is_error`, and `message`, and optional `path` and `packages`. See [Verification findings](#verification-findings) |
| `history`, `status` | `history` prints transaction objects (or one object for `PLAN_SHA256`) with `operation` and `details`. `status` prints revision, pending transaction, `config_updates` (the paths with a vendor copy to review), and on profile images the applied [`release`](#release-identity) (plus `running`, `next_boot`, `next_boot_auto_staged`, `trial`, optional `prefetched_upgrade` with `base_revision`, `packages`, `summary`, `reboot_required`, and optional `reboot_reason`, `publishers`, `publisher_error`, and `end_of_life` on a live host; `end_of_life` has the shape of the `upgrade --check` field); `status --plan PLAN` prints `TransactionProgress` |
| `facet list`, `mediator list` | Active facet rules (or per-facet/per-package resolutions), or mediator group selections and providers |
| `config list` | `pending` vendor copies and `saved` local versions |
| `config status` | An array of preserved configuration paths: `path`, `state`, `packages`, `update_pending`, and `error` when `state` is `unreadable`. See [Configuration status](#configuration-status) |
| `trigger list` | An array of active triggers: `trigger` (`PACKAGE:NAME`), `watch`, and `outputs` |
| `publisher list` | An array of publishers: `name`, `repository`, `track` |
| `publisher set-track --json` | An array of the installed packages the new track would downgrade: `name`, `installed`, and `available` (`null` when the track does not offer the package) |
| `publisher mirror list`, `publisher mirror rank` | Mirror candidates per publisher with source, status, timestamp, and latency |
| `boot list` | An array of boot environments (`auto_staged` is `true` for unblessed auto-staged trials). `invalid` holds the reason an entry file cannot be read, and is `null` otherwise |
| `boot measurements` | `running_handover` and an array of UKI `environments`. See [Boot measurements](#boot-measurements) |
| `boot rollback --dry-run`, `boot activate --dry-run` | `{"target": …, "diff": …}` previewing the target environment and package/path diff. `boot rollback` adds `undone`, the transactions it undoes, newest first, each with `plan_id`, `revision`, and `operation`. With `--prepared PLAN_ID`, `target` is the prepared trial's boot entry ID and `diff` compares the running system with it |
| `etc merge` | `applied` (paths taken from the local tree), `merged` (account databases merged by record), and `conflicts`, each with `path`, `kind` (`both_changed`, `parent_removed`, `not_empty`, or `paired`), and how each side changed the path since the base: `ours` and `theirs`, one of `unchanged`, `added`, `modified`, or `removed`. With conflicts, `applied` and `merged` are empty |
| `kernel livepatch status` | The running kernel's `release`, `build_id` when available, `supported` flag, and `patches` with their `enabled` and `transition` flags |
| `kernel livepatch candidates` | The `status` fields plus `signature_enforced`, `candidates`, `status`, `order`, and optional `reason`. See [Livepatch candidates](#livepatch-candidates) |
| `image diff` | Both images' metadata and their package and path changes |
| `image sbom`, `repo sbom` | Deterministic CycloneDX 1.6 (default) or SPDX 2.3 JSON SBOM for an installed image, image lock, catalog, or signed release profile |
| `repo csaf` | CSAF 2.0 `csaf_vex` JSON document for a signed release profile's advisories and VEX statements |
| `upgrade --check` | The update report, with `status`, `advisories`, `held_back`, `blockers`, `deferred_publishers`, `publisher_freshness`, `changes`, optional `payloads_cached` and `download_bytes` when updates are available, optional `staged_trial` when a pending auto-staged trial already matches the planned upgrade, optional [`phased_update`](#phased-rollout-deferral) when a phased rollout defers the target profile, optional `end_of_life`, an array of ended tracks with `publisher`, `track`, and `successor`, optional `outdated_builds`, an array of packages [built on this machine](../client/system.md#rebuild-or-customize-a-package) that their publisher has since updated, with `package`, `installed`, `publisher`, and `available`, and on profile images the target [`release`](#release-identity) with its `eligibility` |
| `recipe order` | An array of recipes, each with its packages and the recipes it follows |
| `recipe show` | An array of recipes, each with `recipe`, `version`, `upstream_version`, its `packages` (`name`, `publisher`, `version`, `source_repo`, `homepage`), and its `sources` (`name`, `size`, `sha256`, `urls`) |
| `recipe rebuilds` | The changed packages, the packages to rebuild, and their recipes |
| `repo withdrawals`, `repo obsoletions` | The current catalog's withdrawn package IDs with their manifest digests, or its obsoleted package IDs |
| `repo reproducibility list` | An array of active attested packages: `package`, `status` (`unverified`, `reproducible`, or `non-reproducible`), `attestation`, and optional `witness_key` or `reason` |

## Release identity

`status`, `upgrade --check`, and [saved plans](../client/images.md#save-review-and-apply-a-plan)
describe a signed release profile with the same object (see
[Compare a release with an approved composition](../client/profiles.md#compare-a-release-with-an-approved-composition)):

```json
{
  "format": 1,
  "identity": "SHA-256 of the signed constraints",
  "publisher": "canopa",
  "track": "stable",
  "architecture": "x86_64",
  "profile": "desktop",
  "roots": {"desktop/base": "2.0.0-0"},
  "packages": {"desktop/base": "MANIFEST-SHA256", "library/runtime": "MANIFEST-SHA256"},
  "companions": {"seed": "CATALOG-SHA256"},
  "publication": {"catalog": "CATALOG-SHA256", "sequence": 7, "rollout_percentage": 25}
}
```

`identity` changes with the publisher, track, profile name, architecture,
facets, roots, any package's manifest digest, a companion pin, or
the shared-library gate, and stays the same when only the rollout or
advisories change. `packages` maps each package of the composition to its
signed manifest SHA-256, and `companions` each companion publisher to the
catalog the profile pins. `publication` is the primary catalog that carried
the composition: on `status` the one the image applied, on `upgrade --check`
and in a plan the current one. `rollout_percentage` is 100 without a phased
rollout. `upgrade --check` adds `eligibility`: `installed`, `eligible`, or
`deferred`. A saved plan has `release` only when it changes the image's
identity. `format` changes only if the meaning of `identity` does.

## Boot measurements

`boot measurements` describes each registered UKI boot environment as a TPM
verifier needs it, newest first. Split environments are not measured and
have no record:

```json
{
  "running_handover": false,
  "environments": [
    {
      "id": "cps-a47593c2-e985-42d2-92b6-44c7057e1e96-3",
      "name": null,
      "revision": 3,
      "tries_left": null,
      "is_default": true,
      "cmdline": "root=PARTUUID=… rootwait rootfstype=btrfs rootflags=subvolid=277 rw lockdown=integrity",
      "subvolid": 277,
      "uki_sha256": "UKI-SHA256",
      "linux_sha256": "KERNEL-SHA256",
      "initrd_sha256": "INITRAMFS-SHA256",
      "pcr_public_key": "-----BEGIN PUBLIC KEY-----\n…",
      "pcr_signed": true,
      "pcr11": [
        {"phase": "enter-initrd", "sha256": "PCR11"},
        {"phase": "enter-initrd:leave-initrd", "sha256": "PCR11"},
        {"phase": "enter-initrd:leave-initrd:sysinit", "sha256": "PCR11"},
        {"phase": "enter-initrd:leave-initrd:sysinit:ready", "sha256": "PCR11"}
      ]
    }
  ]
}
```

`pcr11` holds the SHA-256 bank value of PCR 11 at the end of each boot phase,
computed from the UKI on the ESP as `systemd-measure calculate` does. A running
system that finished booting reports the last phase. `pcr_public_key` is the
embedded `.pcrpkey` and is `null` without one; `pcr_signed` is `true` when the
UKI carries a signed PCR policy (`.pcrsig`). `tries_left` is `null` for a
known-good environment. `linux_sha256` matches the kernel package's manifest
digest. `running_handover` is `true` when the running kernel came from a
staged kernel handover, whose PCR 11 matches no environment.

## Stability

Field names are lowercase with underscores. A field without a value is
either omitted or `null`, as each command does consistently; read both as
absent.

The JSON documents follow CPS releases rather than carrying their own
format version. A release may add fields. Removing or renaming a field, or
changing its type, is a breaking change and is listed in the release notes.
[`tests/json-output.sh`](../../tests/json-output.sh) pins the shape of the
core `--json` documents to key lists under
[`tests/golden/json`](../../tests/golden/json), so regressions in those
documents cannot happen unnoticed. Files that CPS reads back, such as
saved plans and image locks, carry their own `format` and are described in
[Configuration and data formats](README.md#configuration-and-data-formats).

## Livepatch candidates

`cps kernel livepatch candidates --json` reports the installed livepatches for
the running kernel's GNU build ID. It reads package metadata, module files,
and sysfs, and never loads a module, so a scheduler can run it after every
boot to decide whether activation must be repeated.

Each entry in `candidates` describes one installed package with a module
under `usr/lib/livepatch/BUILD_ID/`:

| Field | Meaning |
| --- | --- |
| `package`, `id` | Package name and exact ID, `cps://PUBLISHER/NAME@VERSION` |
| `module`, `path`, `sha256` | Module name (also its livepatch name in sysfs), installed path, and manifest digest |
| `module_build_id` | GNU build ID of the installed module file |
| `state` | `installed` (not loaded), `loaded` (loaded but not an enabled livepatch), `enabling`, `active`, or `disabling` |
| `loaded_build_id`, `identity` | GNU build ID of the loaded module with this name, and `match`, `mismatch`, or `unknown` against the installed file. `null` when nothing is loaded |
| `after` | Other candidates this one requires, which must be active first |
| `excludes` | Packages this one excludes. A cumulative patch excludes the packages it supersedes |
| `error` | Present when the catalog admission, managed path, digest, or module checks fail |

The top-level `status` is one of:

| `status` | Meaning |
| --- | --- |
| `none` | No installed package has a module for this kernel build |
| `pending` | `order` lists the packages to activate with `cps kernel livepatch apply-package`, first to last; at least one is not active |
| `active` | Every package in `order` is active, and each loaded module has its installed module's GNU build ID |
| `ambiguous` | Metadata does not establish one compatible set, for example two candidates with no `require` between them, or installed candidates that exclude each other. `reason` explains |
| `blocked` | A candidate failed verification, a different module with the same name is loaded, a module must be unloaded first, or the kernel lacks Livepatch or signature enforcement. `reason` explains |

`order` is empty unless `status` is `pending` or `active`. `patches` lists
every registered livepatch, including ones that no installed package owns,
such as an older cumulative patch that the next activation replaces.

## Phased rollout deferral

`upgrade --check` adds `phased_update` only when a
[phased rollout](../publisher/profiles.md#phased-profile-updates) holds this
image back from the target profile. `status` is then `deferred` and the exit
status is `0`.

| Field | Meaning |
| --- | --- |
| `publisher` | Primary publisher of the target profile |
| `profile` | Release profile the image follows |
| `catalog` | SHA-256 of the signed catalog that holds the target profile |
| `percentage` | The target profile's signed `rollout-percentage` (`0` to `99`) |
| `cohort` | This image's cohort for that target (`0` to `99`); the upgrade proceeds once `percentage` exceeds it |

The cohort is a hash of the target publisher, profile name, roots,
composition (manifest digests), and companion pins, together with the
image's rollout identity: the ID of the image where its transaction history
began. Boot environments and clones of one image keep that identity, so for
one target they share a cohort. The percentage and catalog digest are left
out, so widening a rollout without changing the composition keeps every
cohort. A different target can place the same image in another cohort.

The field is absent, and the rollout plays no part, when the image already
has the target composition, when the profile has no `rollout-percentage` or
sets `100`, or when the image has no installed packages. Those cases report
`up_to_date` or `updates_available` as usual. `cps upgrade --force-rollout`
applies a deferred target without changing the cohort.

## Configuration status

`cps config status --json` prints one entry for each path that an installed
package marks as preserved configuration (`preserve=#true`), sorted by path:

| Field | Meaning |
| --- | --- |
| `path` | The path, relative to the image root |
| `state` | `unchanged`, `modified`, `deleted`, or `unreadable`, compared with the default that the package's verified manifest declares |
| `packages` | The names of the installed packages that manage the path |
| `update_pending` | `true` when an upgrade staged a vendor copy that `cps config resolve` has not resolved |
| `error` | Present only when `state` is `unreadable`: why CPS could not inspect the path |

`modified` covers contents, file type, mode, owner, and group. The state
compares with the current default even when no vendor update exists, so a
local edit stays `modified` across upgrades that leave the file alone. The
document never includes file contents or digests, and it does not cover
files that no package manages. The `state` values are a stable set; a
release may add values.

## Verification findings

Each `cps verify --json` finding has these fields:

| Field | Meaning |
| --- | --- |
| `code` | What the finding is about, from the table below |
| `is_error` | `true` for an error, `false` for a note. Each code is always one or the other |
| `message` | A description for people. Its wording may change between releases |
| `path` | The image path, relative to the image root, when the finding is about one |
| `packages` | The names of the installed packages that manage `path`, when any do |

Group and filter findings by `code`, `path`, and `packages` rather than by
`message`. The codes are a stable set: a release may add codes, and
removing or renaming one is a breaking change.

| Code | Error | Meaning |
| --- | --- | --- |
| `dependencies` | yes | The installed packages do not satisfy their dependencies |
| `path-index` | yes | The path ownership index differs from the installed manifests |
| `etc-merge` | yes | `--quick` only: a system command staged an /etc merge that has not run |
| `missing` | yes | A managed path is absent |
| `type` | yes | A managed path has another file type |
| `content` | yes | A file's contents or a symbolic link's target differ |
| `mode` | yes | A file's or directory's permission bits differ |
| `ownership` | yes | The owner or group differs |
| `capabilities` | yes | A file's capabilities differ |
| `hardlink` | yes | A path is not the hard link its manifest declares |
| `unreadable` | yes | CPS could not inspect a managed path |
| `unsealed` | yes | Not with `--quick`: a file in a [verified `/usr`](../setups/btrfs.md#verified-usr) has the right contents but lost its fs-verity seal, so the kernel refuses to read it. The next staged change seals it again |
| `config-modified` | no | A preserved configuration file was edited locally |
| `config-removed` | no | A preserved configuration file was removed locally |
| `unmanaged` | yes | `--pristine` only: a path that no package, trigger, or systemd action owns |
| `link-count` | yes | `--pristine` only: a regular file has unexpected hard links |
| `xattrs` | yes | `--pristine` only: extended attributes other than an SELinux label or declared file capabilities |
| `var-not-empty` | yes | `--pristine` only: an entry inside the /var mount point |
| `var-missing` | yes | `--pristine` only: the /var mount point is missing |

A path that differs in several ways gets one finding, with the first of
`capabilities`, `type`, `content`, `mode`, and `ownership` that applies.
Verification accepts any SELinux label without comparing it, so no code
reports one.
