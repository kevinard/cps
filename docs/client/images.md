# Manage an inactive image

[Documentation](../README.md) · [Clients](README.md)

An inactive image is a root filesystem inside a plain directory on a single
filesystem — useful for building bootable systems, staging changes offline, or
testing updates before touching a live host. (Want a hands-on sandbox first?
Try the [disposable directory walkthrough](../quickstart.md#try-cps-in-a-disposable-directory).)
The transaction and recovery model below applies equally to
[the running system](system.md).

## On this page

- [Change an image](#change-an-image)
- [Save, review, and apply a plan](#save-review-and-apply-a-plan)
- [How a transaction runs](#how-a-transaction-runs)
  - [Unchanged files are not hashed again](#unchanged-files-are-not-hashed-again)
  - [Write order](#write-order)
  - [Triggers](#triggers)
  - [SELinux labels](#selinux-labels)
- [Recover an interrupted transaction](#recover-an-interrupted-transaction)
  - [Choose a recovery command](#choose-a-recovery-command)
- [Abort a transaction](#abort-a-transaction)
- [Replace a directory with a file or symlink](#replace-a-directory-with-a-file-or-symlink)
- [Inspect transaction history](#inspect-transaction-history)
- [Verify an image and locate its state](#verify-an-image-and-locate-its-state)
- [Export an SBOM](#export-an-sbom)
  - [Revisions and SBOM identity](#revisions-and-sbom-identity)
- [Who may use an image](#who-may-use-an-image)
- [Reconcile or remove packages](#reconcile-or-remove-packages)
- [Repair files or restore vendor defaults](#repair-files-or-restore-vendor-defaults)
- [Merge /etc trees yourself](#merge-etc-trees-yourself)
- [Shared-library regressions](#shared-library-regressions)

## Change an image

The same commands that manage [the running system](system.md) work on an
inactive image when you pass `--root`:

```sh
cps install --root image demo/hello
cps upgrade --root image
cps remove --root image demo/hello
```

Each command plans from cached catalogs, previews every package change,
trigger, and path transition, and asks for confirmation before fetching or
writing anything (`-y` confirms automatically; `-n` previews only). For
`upgrade` to have changes to select, publish a newer version or
[sync your mirror](mirrors.md) first. `upgrade --root` prints how long ago
each mirror cache was refreshed, so a stale cache does not look like an
up-to-date image.

Settings commands (`freeze`, `unfreeze`, `mark`, `facet set`,
`mediator set`, `config resolve`) also accept `--root`, while
`install --profile` and `install --lock` always require it. To
initialize an image without writing `image.kdl`, pass `--repo` and
`--trust-root` directly to `cps image create` (see
[cps-image(1)](../reference/man/cps-image.1)).

## Save, review, and apply a plan

To audit an exact change before applying it, or separate downloading from
applying in a build pipeline, save the plan to a JSON file:

```sh
cps upgrade --root image -n --save-plan upgrade.json
cps fetch --root image upgrade.json
cps apply --root image -n upgrade.json
cps apply --root image upgrade.json
```

`-n --save-plan` writes the plan without touching the image, `cps fetch` caches
and verifies the needed payloads, `cps apply -n` runs an optional preflight
check, and `cps apply` journals and runs the transaction. Once recorded, staged
payloads let the transaction finish completely offline.

To check a saved plan before applying it, read these fields:

| Field | Holds |
| --- | --- |
| `request.kind` | What the plan does, such as `install`, `remove`, or `update_profile` for an upgrade that applies the signed release profile |
| `package_changes` | Every package the plan installs, upgrades, downgrades, or removes: `name`, `from` and `to` versions (`null` for an install or a removal), and `publisher` on images with more than one publisher. A package missing here keeps its exact build. |
| `selected` | The signed manifest SHA-256 of every package installed after the plan |
| `freeze_changes`, `intent_changes` | Freezes and local request marks the plan changes |
| `base_revision`, `catalogs` | The image revision and the signed catalog of each publisher the plan was made from |

A package ID names one build: a publisher cannot publish another build of
the same version, and an installed package stays with its publisher until it
is removed. `cps apply` plans the request again from the plan's catalogs and
refuses any difference from the saved plan.

A no-op request prints `Nothing to do.` and commits no revision. `cps apply`
refuses stale plans created before another committed change (`stale plan for
revision N`) and stops on `pre-existing drift` if an unchanged managed file was
modified on disk ([repair the image](#repair-files-or-restore-vendor-defaults)
and re-plan).

## How a transaction runs

Every mutating command (`install`, `upgrade`, `remove`, `apply`, `boot stage`,
and configuration updates) runs the same five-step journaled transaction:

1. **Check.** Verifies the plan against the image revision and catalog pins,
   stages and verifies new payloads, checks unchanged paths, and (on x86-64 and
   AArch64) runs the [shared-library check](#shared-library-regressions).
2. **Record.** Writes the delta journal before touching any target file.
3. **Write files.** Syncs each new file before renaming it into place and syncs
   each changed directory once before advancing journal progress.
4. **Run actions.** Runs systemd actions (`sysusers`, `tmpfiles`, `presets`),
   then [triggers](#triggers) whose watched paths changed, then
   `kernel-install` if a kernel changed or an initramfs was regenerated.
5. **Check again and commit.** Verifies managed paths against the new state,
   commits the SQLite database in one transaction, and advances the revision.

On a running system, CPS also coordinates systemd services around file writes
(see [How live changes apply](system.md#how-live-changes-apply)). Because
`resume` rebuilds the next state from the committed revision and checks each
path against both old and new states, an interruption at any point can be
safely resumed or aborted.

### Unchanged files are not hashed again

To keep transaction time proportional to what changed rather than image size,
CPS records each hashed managed file's inode, size, timestamps, mode, and
owner. On later transactions and `verify --quick`, CPS trusts any file whose
`stat` record still matches — relying on Linux's `ctime` to catch any content,
metadata, or xattr edit — and hashes only the rest. Staged Btrfs snapshots keep
their inodes so records carry over; a copied root re-hashes once.

### Write order

CPS writes files in strict dependency order so even a process launched
mid-transaction on a live host finds new libraries before the binaries that
load them: directories first, then each package after its dependencies
(shared libraries before executables), symlinks after their targets, atomic
directory swaps once ready, and removals last (dependents before dependencies).

### Triggers

Instead of arbitrary maintainer scripts, CPS rebuilds shared derived files
(schema, icon, and font caches, hwdb, initramfs) with confined
[triggers](../maintainer/triggers.md). Each needed trigger runs once per
transaction inside Bubblewrap (`/usr/bin/bwrap` required on the host) with a
read-only image, no network, and write access only to its declared outputs
(using a user namespace for rootless builds). A caller that cannot create
namespaces can use
[`--trigger-sandbox=landlock`](../maintainer/triggers.md#run-handlers-without-namespaces)
instead.

Trigger outputs belong to the trigger's package, are skipped by `verify`
content checks, and disappear when the trigger is removed. If a handler fails
or exceeds its timeout (default 300 seconds), package files are already in
place and `cps status` reports `Offline actions pending`: fix the cause and
[resume](#recover-an-interrupted-transaction) (completed triggers are journaled
and skipped), or [abort](#abort-a-transaction).

### SELinux labels

When the image ships an SELinux policy, CPS labels every file, directory, and
symlink it writes, including trigger outputs, with the context the policy gives
the path. It reads the policy that the image's `/etc/selinux/config` names in
`SELINUXTYPE`, from `contexts/files/file_contexts` and its `.homedirs`,
`.local`, and `.subs` companions, so local `semanage fcontext` rules apply. The
label is set before the path appears, and a transaction that changes anything
under `/etc/selinux` relabels every managed path afterwards.

Labels do not turn SELinux on: a kernel without `selinux` in `lsm=` stores
them like any other attribute, so an image can ship a policy without enforcing
it. Only root can write them, so images that an unprivileged user builds stay
unlabeled. Verification accepts a label on any path but does not compare it
with the policy.

CPS labels only what it manages. Before enabling SELinux on an existing system,
relabel the rest, such as `/var`, `/home`, local `/etc` files, and generated
trigger outputs from before the policy, for example with `touch /.autorelabel`
before the next boot.

## Recover an interrupted transaction

If a transaction stops before committing, its journal and staged payloads stay
in the image, the committed revision does not advance, and CPS refuses new
plans until you finish or undo it. Check the pending state with:

```sh
cps status --root image
cps status --root image --plan upgrade.json
```

`cps status` prints the pending phase (`File writes pending`, `Offline actions
pending`, `Live actions pending`, or `Abort in progress`) and the command to
run next. With `--plan`, it reports whether the plan is `planned`,
`payload_validated` (with `--validate`), `applying`, `aborting`, `blocked`,
`superseded`, or `applied` (add `--json` for scripts; see
[cps-status(1)](../reference/man/cps-status.1)).

### Choose a recovery command

| Situation | Running system | Inactive image |
| --- | --- | --- |
| Process was interrupted, or a trigger/systemd/kernel step failed and you fixed the cause | `sudo cps resume` | `cps resume --root image`, or `apply` with the same plan |
| Resume reports that managed files are damaged | `sudo cps resume --repair` | `cps resume --root image --repair` |
| You no longer want the change, or cannot fix its cause | `sudo cps abort` | `cps abort --root image` |
| Abort lists payloads it cannot find | add `--fetch` | add `--fetch` |
| An abort was interrupted or a trigger failed during it | run `sudo cps abort` again | run `cps abort --root image` again |
| No transaction is pending, but managed files are damaged | `sudo cps repair` | [`cps repair --root image`](#repair-files-or-restore-vendor-defaults) |
| You want the vendor default of an edited config file | `sudo cps revert PATH` | [`cps revert --root image PATH`](#repair-files-or-restore-vendor-defaults) |
| A staged change waits for a reboot you no longer want | `sudo cps boot discard-trial` | |

`resume` is usually what you want because it finishes the planned work offline
from staged payloads; pass `--repair` if managed files on disk differ (local
edits to preserved config files are kept). `repair` and `revert` are normal
transactions on a clean image, and a staged boot change never modifies `/` so
you [discard the trial](../setups/btrfs.md#retention-and-pruning) instead of
aborting.

## Abort a transaction

When a transaction cannot finish or you no longer want the change, roll the
image back to its committed revision (omit `--root` on a running system):

```sh
cps abort --root image
cps abort --root image --fetch
```

`abort` reverses every journaled write in reverse order, re-runs committed
systemd actions and triggers, restores replaced catalog archives, and clears
the pending record. Your committed revision and history stay intact, so the
same saved plan can still be applied later.

Every write keeps the file it replaces or removes in the transaction's
staging directory until the commit, so `abort` restores the exact earlier
contents locally, offline, and including local edits. Before touching disk,
`abort` checks that it can restore every modified path. It looks in staging
first and then in publisher caches, and if anything is missing, it stops and
lists what is needed. That happens only when a staged copy is gone. Pass
`--fetch` to download missing committed payloads from mirrors in one step.
`--fetch` cannot recover unpackaged content, such as a locally edited config;
restore it from a backup or finish with `resume`.

### Other programs writing during a transaction

CPS checks each path just before it writes it. If another program, such as an
editor or a service, changes a path after that check and before CPS replaces
or removes it, CPS puts the newer version back, stops the transaction, and
keeps it pending. Resolve the change, then `resume` or `abort`. A program that
keeps writing a file in place after CPS has replaced it is not detected, just
as with other package managers.

Abort is journaled and one-way: once `cps status` reports `Abort in progress`,
re-run `cps abort` to finish it (`cps resume` also finishes an in-progress
abort, without fetching). Abort restores managed paths only — it cannot remove
user accounts already created by offline `sysusers` or delete a newly prepared
kernel.

## Replace a directory with a file or symlink

A release can atomically turn a directory into a file or symlink (like a merged
`/usr` turning `bin` into a link to `usr/bin`), or the reverse, in one
transaction (see
[Change the file layout between versions](../maintainer/manifests.md#change-the-file-layout-between-versions)).

CPS never discards local content. If a directory being replaced contains
anything the transaction would not remove (`not managed by CPS`, `locally
modified configuration`, `retained local configuration`, or `kept by this
transaction`), planning stops and lists every blocking path:

```text
cps: cannot replace directory usr/share/demo: this transaction would not remove these paths beneath it:
  usr/share/demo/local.txt (not managed by CPS)
Move or remove them, or restore vendor configuration with revert, then plan again
```

Move or remove those paths, or [revert](#repair-files-or-restore-vendor-defaults)
modified configuration to its vendor default, then re-plan. Locally edited
configs relocated by the release via `original-name` move with your edits
intact, and trigger outputs regenerate automatically. CPS stages the complete
replacement and swaps it atomically via `RENAME_EXCHANGE` (with a journaled
fallback where unsupported), so both `resume` and `abort` recover cleanly from
any interruption.

## Inspect transaction history

List completed transactions or inspect one by its SHA-256 digest (add `--json`
for scripts):

```sh
cps history --root image
cps history --root image PLAN_SHA256
```

Without a digest, `history` prints the newest 20 completed plans (`--limit`
changes the count). History works offline, carries into staged boot
environments, omits aborted transactions, and omits wall-clock timestamps so
independently built images stay byte-for-byte reproducible.

## Verify an image and locate its state

Verify an image's files, metadata, and signatures offline against its installed
manifests:

```sh
cps verify --root image
cps verify --root image --quick
cps verify --root image --pristine
```

| Mode | What it checks | Best used when |
| --- | --- | --- |
| Full `cps verify` | Hashes every managed file and checks directories, links, modes, owners, signed manifests, and archived catalogs. | Auditing for tampering below the filesystem. |
| `cps verify --quick` | Trusts recorded [fingerprints](#unchanged-files-are-not-hashed-again) (read-only), checks metadata and `/etc` merge completion, and hashes only changed or unrecorded files. | Fast health checks (used by boot verification). |
| `cps verify --pristine` | Checks all package paths, flags unmanaged files outside image state (including anything inside `var` or a missing `var`), and rejects unexpected hard links or undeclared xattrs (a `security.selinux` label is expected). | Validating a freshly built offline root *before* provisioning or booting. |

Pass package names or `--path /path` to narrow on-disk checks, and `--json` for
scripts. `verify` refuses to run while a transaction is pending, and both
`verify` and `image diff` exit with status `3` when problems or differences are
found (see [exit statuses](../reference/exit-status.md)).

Every image stores its SQLite database (`state.sqlite`), staging directory,
prepared kernels, and pending vendor config proposals under `/.cps/`. It is on
the image root's own filesystem, so each snapshot carries the exact state
matching its files. `/usr` must be on that filesystem too: CPS refuses a root
whose `/usr` is a separate mount or a nested Btrfs subvolume, except for a
running [verified `/usr`](../setups/btrfs.md#verified-usr).

## Export an SBOM

Export a deterministic CycloneDX 1.6 (default) or SPDX 2.3 JSON SBOM from an
installed image, a portable image lock, or a verified repository catalog or
signed release profile:

```sh
cps image sbom --root image --include-provenance -o image.cdx.json
cps image sbom --lock desktop.lock.json --format spdx -o image.spdx.json
cps repo sbom --repo repo --trust-root canopa.trust.json --profile server
```

For signed profiles that include companion publishers, pass repeatable
`--companion REPO:TRUST_ROOT` arguments to `cps repo sbom`. Set
`SOURCE_DATE_EPOCH` for reproducible timestamps across independent exports.

### Revisions and SBOM identity

An image revision is a local counter: it starts at `0` when the image is
created and advances by one per committed transaction, and a staged trial
continues its parent's count. Two hosts can share a revision and differ in
every package, so compare package sets or SBOMs across hosts, never
revisions. Each image and boot environment also has its own image ID, except
that images composed from one [lock](profiles.md#provisioning-the-same-composition-on-another-machine)
share the ID it gives them.

SBOM bytes depend only on these inputs:

| Input | `--root` | `--lock` |
| --- | --- | --- |
| CPS version, `--format`, and timestamp (`SOURCE_DATE_EPOCH`, else the current time) | Yes | Yes |
| Architecture and release profile name | Yes | Yes |
| Each package's publisher, name, version, and manifest SHA-256 | Yes | Yes |
| Image ID and revision | Yes | No |
| Manifest metadata (summary, license, links) and resolved dependencies | Yes | No |
| Catalog pin of each publisher | With `--include-provenance` | Yes |
| Build attestation digests | With `--include-provenance` | No |

The serial number and SPDX namespace derive from the same inputs. A `--root`
export always differs between hosts because it names the image. To give
every host with the same composition one blob, export from an image lock with
a fixed timestamp and hash the file:

```sh
cps image lock --root / > host.lock.json
SOURCE_DATE_EPOCH=0 cps image sbom --lock host.lock.json -o host.cdx.json
sha256sum host.cdx.json
```

Hosts with the same packages, catalog pins, architecture, and profile then
write identical bytes, provided they run the same CPS version. Keep the
digest and the mapping from hosts to blobs outside CPS, and expect new
digests after a CPS upgrade.

## Who may use an image

Because CPS trusts an image's publishers, trust roots, and journal as the
caller's own configuration, it only operates on an image owned exclusively by
the invoking user (not writable by group or others). Root operates only on
root's images, and a regular user only on their own.

When a non-root user builds an image (such as a rootless
[disk image](../setups/disk-image.md)), CPS writes files as that user while
manifests still record `root` ownership. Once root needs to manage that image
(for instance after booting it), run `cps image adopt` once on a clean image:

```sh
sudo cps image adopt --root /
```

`adopt` verifies package files, transfers user-owned paths on the image's own
filesystem to root (leaving nested mounts and `/var` untouched — `/var` is
never part of an image and stays an empty mount point for
[shared `/var`](../setups/btrfs.md#share-var-between-boot-environments)), runs
`systemd-sysusers` for missing package accounts, applies manifest owners and
capabilities, and records root as owner. Before a file gets set-ID bits or
capabilities, adoption requires that no process has it open for writing, which
it checks with a file lease, so the image's filesystem must support leases
(not NFS). Always adopt *before* staging changes
or capturing environments; if adoption is interrupted, re-run `cps image adopt`
before any other CPS command.

## Reconcile or remove packages

Converge an inactive image to an exact package list or clean up unused
dependencies offline:

```sh
cps install --root image --exact NAME ...
cps remove --root image NAME ...
cps autoremove --root image -n
```

`install --exact` reconciles the image to just the named packages and their
required dependencies, previewing removals. `remove` refuses if anything
remaining depends on the target. `autoremove` drops unused automatic
dependencies (run `cps mark --root image explicit NAME` first to keep one).
Both `install --exact` and `remove` preserve locally edited `preserve=#true`
files.

## Repair files or restore vendor defaults

Restore damaged managed files or reset an edited config file to its packaged
default:

```sh
cps repair --root image
cps repair --root image --path /usr/bin/example
cps revert --root image /etc/example.conf
```

`repair` checks all installed packages (or the package names or `--path` you
give) and restores damaged files, links, and directory metadata from verified
payloads while leaving local edits or deletions on `preserve=#true` files
intact. `revert` intentionally replaces an edited or removed `preserve=#true`
file with the installed package's default and clears any pending vendor
proposal for it.

## Merge /etc trees yourself

A program that builds and switches its own roots can use the merge that CPS
runs [at shutdown](../setups/btrfs.md#merging-etc-at-shutdown):

```sh
cps etc merge --base old/usr/share/factory/etc --theirs new/usr/share/factory/etc \
    --ours /srv/zone/etc --into /srv/zone/etc
```

Each argument is an `/etc` tree itself. CPS carries the changes from `--base` to
`--ours` into a copy of `--theirs`, and merges account databases record by
record. It needs no image, namespaces, or mounts, and no privileges beyond those
that copying the files takes. No package policy applies, so any path that both
sides changed differently is a conflict.

A conflict exits with 3, lists the paths, and leaves `--into` untouched.
Otherwise CPS builds the merged tree in `.NAME.cps-etc-merge` beside `--into`,
renames it into place, and removes the directory it replaced. An interrupted
merge leaves `--into` as it was or fully merged; run it again to clean up. A
caller under Landlock needs write access to that parent directory, including
`LANDLOCK_ACCESS_FS_REFER`.

## Shared-library regressions

On **x86-64** and **AArch64**, CPS checks before touching any files that no
managed ELF binary loses a compatible managed interpreter or shared library
that worked before (checking `DT_RUNPATH`/`DT_RPATH`, default library
directories, ELF compatibility, and GNU version nodes). This runs automatically
across all mutating commands and names every affected package, binary, and
missing library if anything would break.

Preflight cached payloads and ELF regressions on a saved plan with
`cps fetch --root image upgrade.json` followed by
`cps apply --root image -n upgrade.json`. To audit an installed image's managed
ELF closure offline without a baseline or repository, run
`cps verify --root image --runtime` (see
[cps-verify(1)](../reference/man/cps-verify.1)).
