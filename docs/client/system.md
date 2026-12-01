# Manage a running Btrfs system

[Documentation](../README.md) · [Clients](README.md)

On an installed Canopa machine, CPS commands act directly on your running Btrfs
root using `/etc/cps/image.kdl` (pass `--config PATH` to point at another
configuration file). For initial installer setup, see
[Set up Btrfs boot environments](../setups/btrfs.md).

Every change runs the same journaled transaction as an offline image — see
[How a transaction runs](images.md#how-a-transaction-runs) — with extra
coordination for live services and automatic rollback snapshots.

## On this page

- [Search, install, and upgrade](#search-install-and-upgrade)
  - [How catalog refresh and mirror failures work](#how-catalog-refresh-and-mirror-failures-work)
- [Check updates and diagnose held packages](#check-updates-and-diagnose-held-packages)
  - [Understanding the JSON report and exit codes](#understanding-the-json-report-and-exit-codes)
  - [Diagnose why a package is held back](#diagnose-why-a-package-is-held-back)
- [Remove packages and select publishers](#remove-packages-and-select-publishers)
- [Freeze packages and change settings](#freeze-packages-and-change-settings)
- [How live changes apply](#how-live-changes-apply)
  - [Automatic rollback backups](#automatic-rollback-backups)
- [Stage changes for the next boot](#stage-changes-for-the-next-boot)
  - [Local changes before the reboot](#local-changes-before-the-reboot)
  - [Switch to a staged kernel with handover](#switch-to-a-staged-kernel-with-handover)
  - [Apply a livepatch](#apply-a-livepatch)
- [Recover an interrupted change](#recover-an-interrupted-change)
- [Follow a saved plan](#follow-a-saved-plan)
- [Repair, restore defaults, and verify](#repair-restore-defaults-and-verify)
- [Install a package's build dependencies](#install-a-packages-build-dependencies)

## Search, install, and upgrade

Everyday package management follows a simple loop: search for a package,
install it, check for system updates, and apply them:

```sh
cps search htop
sudo cps install apps/htop
sudo cps upgrade --check
sudo cps upgrade
cps status
```

Before downloading or modifying a single file, `install` and `upgrade` solve
dependencies and show you a complete preview: packages to add or update,
services that will reload or restart, triggers that will run, and whether the
change applies live or needs a reboot. Confirm once to proceed, or pass
`--dry-run` to preview without touching the system and `--yes` to skip the
prompt in scripts.

Ordinary changes apply straight to the running root. Restart any interactive
applications that were already open so they pick up the new binaries. If you
want to build and install a project directly from a Git repository, see
[Install and track a branch](../maintainer/git.md#install-and-track-a-branch).

### How catalog refresh and mirror failures work

`cps upgrade` and `cps upgrade --check` refresh all configured mirrors before
planning. `cps install` reuses `image.kdl` mirrors whose cached catalog is less
than an hour old (refreshing older ones) and skips refreshing URL-added
publishers. Pass `--no-refresh` to plan strictly from your cached catalogs
(downloading uncached payloads can still reach the mirror).

By default, if a mirror fails to refresh, CPS stops the upgrade rather than
silently keeping you on an outdated catalog.

<details markdown="1">
<summary>Optional publisher deferral and <code>--base-only</code> upgrades</summary>

- If an optional publisher's
  [refresh policy](publishers.md#refresh-policy-for-mirror-publishers) allows
  deferral, CPS skips it during an outage and upgrades your distribution
  repositories while leaving that publisher's packages at their current
  versions. If a deferrable publisher fails later during payload download, CPS
  previews a new distribution-only plan and asks for confirmation again (unless
  you passed `--yes`).
- Pass `--base-only` to `upgrade` or `upgrade --check` to upgrade only
  distribution publishers from the start (your primary publisher, signed
  profile companions, and publishers declared in `/etc/cps/image.kdl`). Package
  dependencies still apply, so an incompatible add-on can still hold back a
  base upgrade.

</details>

## Check updates and diagnose held packages

To check for pending updates in a script or monitoring job without modifying
your system or boot selection, run:

```sh
sudo cps upgrade --check --json
```

This refreshes configured mirrors just like `upgrade` (or pass `--no-refresh`
to stay on cached catalogs). Progress messages go to stderr while the JSON
report goes to stdout.

### Understanding the JSON report and exit codes

`upgrade --check` uses its exit code so scripts can act on the result directly:
`0` means you are up to date (or updates are deferred by a phased rollout or
refresh policy), `3` means actionable updates are ready, and `1` means the
upgrade is blocked (including when packages are held back and nothing else can
advance). See [exit statuses](../reference/exit-status.md). A single check can
report both actionable updates and held-back packages.

<details markdown="1">
<summary>JSON output fields for <code>upgrade --check --json</code></summary>

- `status`: `up_to_date`, `updates_available`, `deferred`, or `blocked`. No
  actionable changes with held-back packages reports `blocked` (exit `1`); no
  actionable changes, no held-back packages, and only deferred publishers
  reports `deferred` (exit `0`).
- `changes`: Planned package installs, updates, and removals.
- `advisories`: Security or release advisories from the target signed profile
  matching installed packages (`id`, `affected`, `summary`, optional `action`).
- `phased_update`: Present when a signed rollout defers an upgrade (profile,
  target catalog, rollout percentage, and image cohort).
- `held_back`: Packages where current catalogs offer a newer version than the
  plan selects (installed, newest available, selected version or `null`, plus
  any freeze reason).
- `blockers`: Errors preventing a plan (such as a pending trial boot or an
  unsatisfiable release profile).
- `deferred_publishers` and `publisher_freshness`: Any deferred optional
  publishers and the
  [refresh age and policy](publishers.md#refresh-policy-for-mirror-publishers)
  of each mirror publisher.
- `reboot_required` / `reboot_reason`: Boolean (`false` when `deferred`, `null`
  when `blocked`) and the reason a reboot is needed (`null` when `blocked`).

</details>

### Diagnose why a package is held back

When an upgrade leaves a package on an older version, ask CPS why the newest
version could not be selected:

```sh
sudo cps upgrade --check --explain library/libdisplay
```

CPS probes that version against the same catalog pins and prints the solver or
build-trust error blocking it (or tells you it would install cleanly if
requested explicitly), without changing the normal upgrade plan.

## Remove packages and select publishers

Removing software works offline from your installed package database and uses
the same preview and staging rules as `install`:

```sh
sudo cps remove --dry-run apps/htop
sudo cps remove apps/htop
sudo cps autoremove
```

`remove` refuses to uninstall anything still needed by another package
(including shared libraries). `autoremove` cleans up automatic dependencies
that neither your explicit packages nor your signed release profile need
anymore.

If you install a new package that multiple publishers offer, an interactive
`cps install` asks which publisher to use (press Enter for the first, or type a
number). In scripts, `--yes` and `--dry-run` follow your configured publisher
order, or you can name a publisher or version explicitly such as
`cps://canopa/apps/htop` or `apps/htop@1.0.0-0` (see
[package selectors](queries.md#package-selectors-and-versions)). Once
installed, a package stays with its original publisher.

## Freeze packages and change settings

You can hold a package at its current version while waiting on a driver fix or
regression test, list active freezes, and lift the freeze later:

```sh
sudo cps freeze --reason "Wait for the driver update" library/libdisplay
cps list --frozen
sudo cps unfreeze library/libdisplay
```

`freeze`, `unfreeze`, and `mark` only update recorded state, so they take
effect immediately without a backup snapshot. `facet set`, `variant set`, and
`mediator set` can change files on disk and follow the same live-or-staged
rules as `install` (pass `--stage` to force a trial reboot). `config resolve`
is the one exception: it always runs on an inactive root with `--root`, such as
a staged or captured environment. See [Configure an image](configuration.md)
for details on each setting.

## How live changes apply

When an update applies directly to `/`, CPS coordinates everything needed to
keep the running machine coherent. It stops services whose unit files are being
removed, writes new files in [dependency order](images.md#write-order) so
libraries land before the binaries that load them, runs any matching
[triggers](images.md#triggers), reloads systemd when unit files change, and
restarts affected services.

Because CPS tracks unchanged files by
[fingerprint](images.md#unchanged-files-are-not-hashed-again), update time
depends on how much changed rather than the total size of your system. Live
updates advance the package revision while keeping the same boot entry.

<details markdown="1">
<summary>Command locking, service timeouts, and atomic directory swaps</summary>

- Mutating commands take turns automatically: a second command prints
  `Waiting for another CPS command to release the boot environments` until the
  first finishes. The `Proceed?` prompt does not hold the lock; once you
  confirm, CPS re-acquires it and stops if another command changed the system
  in the meantime.
- Services whose units are removed stop *before* their files are deleted so
  `ExecStop` still works.
- Directory-to-symlink transitions (such as `/bin` becoming a symlink to
  `/usr/bin`) swap atomically via `RENAME_EXCHANGE` once the target is ready.
  CPS refuses before starting if unmanaged files or edited configuration sit
  inside the directory (see
  [path transitions](images.md#replace-a-directory-with-a-file-or-symlink)).
- CPS waits up to two minutes for systemd jobs before committing. A failed or
  timed-out job leaves the transaction pending so you can fix the issue and
  [resume](#recover-an-interrupted-change).
- New services follow the image's preset policy, and new `tmpfiles.d` rules
  create their `/var` paths immediately so new services can start without
  rebooting (packages never ship `/var` directly; see
  [shared /var](../setups/btrfs.md#share-var-between-boot-environments)).

</details>

### Automatic rollback backups

Before every live change, CPS snapshots your running root into a known-good
boot environment titled `Canopa backup` without changing what boots next. If a
live update causes problems, select the backup and reboot:

```sh
cps boot list
sudo cps boot activate "$backup_id"
```

Backups count toward your
[retention policy](../setups/btrfs.md#retention-and-pruning) and use ESP space
for their boot files. Set `live-backup=#false` in `boot-btrfs` if you prefer to
apply live updates without them (see
[Backups before live changes](../setups/btrfs.md#backups-before-live-changes)).

## Stage changes for the next boot

Whenever a change touches the kernel, initramfs, bootloader, systemd, dynamic
loaders, a tracked Git package, a package marked
[`requires-reboot`](../maintainer/manifests.md#require-a-trial-boot), or a
boot-path trigger, CPS leaves `/` untouched. Instead, it clones your running
root into a fresh Btrfs snapshot, applies the update there, and selects that
snapshot as a **trial** for the next reboot while keeping your current root as
the fallback.

You can also force staging on any ordinary `install`, `upgrade`, `remove`, or
`autoremove` with `--stage`:

```sh
sudo cps install --stage --yes apps/htop
sudo cps upgrade --stage --dry-run
```

While a trial is waiting for reboot, package commands refuse to change `/` so
pending changes never diverge across roots. Reboot cleanly to test and bless
the trial, or cancel it with `sudo cps boot discard-trial`.

<details markdown="1">
<summary>Automatic staging paths, shared <code>/var</code>, and space checks</summary>

- Boot-critical paths that always trigger staging: `boot`, `efi`, `etc/cps`,
  `etc/crypttab`, `usr/lib/firmware`, `usr/lib/kernel`, `usr/lib/modules`,
  `usr/lib/systemd/boot`, `usr/lib/systemd/systemd`, and dynamic loaders under
  `usr/lib/ld-linux*` or `lib64/ld-linux*`.
- Staging never touches `/var`; the trial's `tmpfiles.d` declarations run when
  it boots, and its logs remain in `/var` even after a rollback.
- Before staging, CPS checks Btrfs free space and prunes old environments under
  your `boot-btrfs` [retention policy](../setups/btrfs.md#retention-and-pruning).

</details>

### Local changes before the reboot

Because a staged trial is a snapshot taken at staging time, any edits you make
in `/etc` afterward (like changing a password or adding a user) are not in the
trial yet. When you shut down cleanly with `systemctl reboot`,
`cps-finalize-trial.service` runs a three-way merge between your running
`/etc`, the trial's `/etc`, and `/etc` as it looked at staging time.

Edits made only on the running root carry straight over. Account files
(`passwd`, `group`, `shadow`, `gshadow`, `subuid`, `subgid`) merge record by
record, and preserved configs edited on both sides keep your local file while
queuing a
[pending configuration update](configuration.md#reviewing-configuration-updates).

After booting into the trial, check whether anything was set aside as
`saved local`:

```sh
sudo cps config list
sudo cps config diff /etc/hostname
```

Copy anything you want to keep, then remove the saved copy. You can inspect the
shutdown merge log with `journalctl -b -1 -u cps-finalize-trial`.

<details markdown="1">
<summary>Merge conflicts, local drift, and ungraceful reboots</summary>

- Running-only edits carry over full metadata: contents, mode, owner, extended
  attributes, symlink target, creation, or removal.
- In account files, if both sides assigned the same UID or GID to a new
  account, the file is treated as a conflict.
- For any other path changed on both sides, CPS keeps the trial's version and
  saves your running copy under
  `usr/lib/sysimage/cps/config-updates/etc-merge/` in the trial (one directory
  per merge). Local edits to non-preserved package files count as
  [drift](images.md#repair-files-or-restore-vendor-defaults) and are saved the
  same way, while a removed package file stays removed. `config diff` reads
  both files inside the image and compares symlinks by target.
- A crash, power cut, or `reboot --force` skips the shutdown merge. Staging
  marks the trial as needing the merge, so its health check fails and the
  machine falls back to your previous root with your `/etc` changes intact.
- The merge swaps the new `/etc` in atomically. If merging fails, CPS leaves
  the trial untouched and cancels it so the next boot starts your fallback
  safely (see [Merging /etc at shutdown](../setups/btrfs.md#merging-etc-at-shutdown)).

</details>

### Switch to a staged kernel with handover

On an x86-64 server configured with Linux Kexec Handover (KHO) and the Live
Update Orchestrator (LUO), you can kexec directly into a staged upgrade without
going through firmware:

```sh
sudo cps upgrade --stage --yes
sudo cps boot handover
```

Handover still restarts userspace, interrupting ordinary workloads and dropping
open TCP connections (cooperating services can preserve supported state such as
a `memfd` using systemd's `FileDescriptorStoreMax=` and
`FileDescriptorStorePreserve=yes`). When a fix is available as a livepatch, use
livepatching instead to keep workloads running in place.

<details markdown="1">
<summary>Handover requirements and boot flow</summary>

- Uses `/etc/cps/image.kdl`. Both running and target kernels need compatible
  KHO and LUO support, with `kho=on` and `liveupdate=on` each appearing once
  before `--` in both `/proc/cmdline` and the staged entry's options
  (`cps.handover=` is reserved for CPS).
- Both roots need systemd 261 or newer and CPS with staged handover support.
  Running systemd must finish shutdown itself: CPS rejects an active `exitrd`
  hook or an already-loaded kexec image (`/sys/kernel/kexec_loaded` non-zero).
- The staged entry must have an initramfs (split entry or single-profile UKI;
  UKIs with `.ucode`, `.dtb`, or `.dtbauto` sections are rejected, and any
  `kexec_file_load` signature must cover the inner kernel too). Reserve enough
  KHO scratch memory to load both.
- CPS checks that the kernel can load the staged artifacts, disarms the trial
  for firmware boot (leaving the fallback selected, re-arming if starting
  `kexec.target` fails), and locks out other CPS commands while
  `/run/cps/staged-handover` exists. At shutdown, the finalizer merges `/etc`
  and loads the checked artifacts. After kexec, `cps-handover-bless.service`
  (enabled by default) runs `cps boot bless` to promote the root and run
  retention pruning if health checks pass; otherwise a firmware reboot returns
  to the fallback.

</details>

### Apply a livepatch

When a kernel fix ships as a livepatch package, you can patch the running
kernel without rebooting or restarting services. Check your running kernel's
GNU build ID, install the matching package, activate it, and verify:

```sh
cps kernel livepatch status
sudo cps install --yes livepatch/server-2026-01
sudo cps kernel livepatch apply-package livepatch/server-2026-01
cps kernel livepatch status
```

CPS checks the target build ID, module digest, and catalog admission before
loading the module. Installing and activating are separate steps, so after a
reboot you must activate the patch again if the running kernel still needs it.
To undo an active patch, run `sudo cps kernel livepatch disable MODULE` and
wait for the transition before removing the module.

<details markdown="1">
<summary>Livepatch requirements, timeouts, and standalone testing</summary>

- `apply-package` takes a bare package name (no `@VERSION` or `cps://`) and
  requires a clean image with no pending transaction.
- The running kernel must trust the publisher's module signing certificate and
  enforce module signatures (`CONFIG_MODULE_SIG_FORCE=y` or
  `module.sig_enforce=1`).
- `apply-package` and `disable` accept `--timeout SECONDS` (default `30`), and
  `status` accepts `--json`. If a command times out, check `status` for an
  ongoing kernel transition before retrying.
- For standalone testing outside a package, run
  `cps kernel livepatch apply MODULE --sha256 DIGEST --kernel-build-id ID [--timeout SECONDS]`.
  Publishers build livepatch packages with
  [`cps kernel livepatch build`](../publisher/publishing.md#build-and-publish-a-kernel-livepatch).

</details>

## Recover an interrupted change

If a live update stops before committing — because of a power cut, crash, or a
failing trigger or service — `cps status` tells you what is pending:

```text
Transaction 2fbac149… is incomplete. Run cps resume, or cps abort to undo it.
```

Other package commands pause until you finish or undo the pending transaction.
Normally, fix whatever caused the failure (for example, a service configuration
error) and finish the update with `sudo cps resume`. If `resume` reports that
managed files on disk differ, pass `sudo cps resume --repair` to restore them
from verified staged payloads while keeping your local edits to preserved
configuration.

If you would rather undo the change and return to the committed revision, run
`sudo cps abort` (add `--fetch` if CPS reports it needs to download original
payloads from a mirror). Run it without `--root`, since CPS will not abort a
live transaction as an offline image. Once an abort starts, the transaction can
only move backward; if an abort itself is interrupted, simply run
`sudo cps abort` again (`cps resume` also finishes an abort, without fetching).
See the [recovery table](images.md#choose-a-recovery-command) and
[Abort a transaction](images.md#abort-a-transaction) for every case.

<details markdown="1">
<summary>How a live abort restores services</summary>

After rolling back every journaled path on disk, `cps abort` stops active
services whose units it is removing (before deleting their files), runs the
triggers needed by the restored files so caches and initramfs match the
committed packages, reloads systemd and restarts affected running services, and
starts again any service that the interrupted transaction had stopped when
removing its unit.

</details>

## Follow a saved plan

If you want to review an exact upgrade ahead of time, download its files early,
and apply it later during a maintenance window, save the plan with
`--save-plan`:

```sh
sudo cps upgrade --dry-run --save-plan upgrade.json
sudo cps fetch upgrade.json
sudo cps apply upgrade.json
```

The plan records whether it runs live, as a staged trial, or as a recovery
root, so `cps apply` carries out the exact transaction you reviewed. You can
pre-check cached payloads with `cps apply --dry-run upgrade.json` and inspect a
plan's state at any point with `cps status --plan upgrade.json`.

<details markdown="1">
<summary>Saved-plan safety checks and status phases</summary>

- `cps apply` without `--root` refuses a stale plan (made before another change
  to `/`) or a live plan that now requires a reboot (for instance after
  `stage-packages` changed). Running-system plans only run without `--root`,
  and `--root` plans only run with `--root`.
- `cps status --plan PATH` prints the plan's SHA-256, phase, revision, and boot
  environment when applicable. Pass `--json` for scripts (snake_case phases
  like `prepared_for_boot`), and `--validate` to verify cached payloads before
  apply (`payload_validated`).
- Live plans report the
  [transaction phases](images.md#recover-an-interrupted-transaction) and
  `applied`. Staged plans report `prepared_for_boot`, `staged_for_boot`,
  `trial_boot`, `booted_known_good`, or `inactive_boot_environment`.

</details>

## Repair, restore defaults, and verify

Check your system offline against its signed manifests, restore damaged package
files, or reset an edited config file back to its packaged default:

```sh
sudo cps verify --quick
sudo cps verify
sudo cps repair --dry-run
sudo cps revert /etc/example.conf
```

`cps verify --quick` checks recorded file fingerprints and the shutdown `/etc`
merge marker (just as the boot health unit does). Omit `--quick` to rehash
every managed file on disk. Both forms accept `--json` and exit with status `3`
when problems are found (see
[Verify an image](images.md#verify-an-image-and-locate-its-state) and
[exit statuses](../reference/exit-status.md)).

`cps repair` restores damaged managed files using the installed manifests and
exact payload digests (narrow it with package names or `--path /usr/bin/example`,
and use `sudo cps resume` if interrupted). `cps revert /etc/example.conf`
restores that configuration file to the installed package's default and clears
any pending vendor proposal for it.

<details markdown="1">
<summary>Staged recovery repairs (<code>cps repair --stage</code>)</summary>

`cps repair --stage` builds and verifies a separate recovery root from `/` and
prints its path without changing boot selection. CPS takes this path
automatically whenever a repair or revert touches boot-sensitive files. During
trial activation, CPS verifies the staged root's parent as fallback; if the
parent is damaged, the prepared root remains available for offline recovery.

</details>

## Install a package's build dependencies

If you want to compile or hack on a published package locally, you can install
the build dependencies from its recipe without installing the package itself or
running its build script:

```sh
sudo cps install --build-deps apps/htop
sudo cps install --build-deps --dry-run cps://canopa/apps/htop@1.0.0-0
cps install --root build-image --build-deps --yes apps/htop apps/other
```

CPS finds the newest available version of each named package (or the exact
version you specify), checks the publisher's
[archived build inputs](../publisher/rebuilds.md#archive-build-inputs) and
build attestation, and installs the union of the recipes' `toolchain` requests
as explicit packages (with transitive dependencies marked automatic).

<details markdown="1">
<summary>Rules for <code>--build-deps</code> vs. reproducing a historical build</summary>

- Publisher selection follows your publisher order and sticky publishers; any
  output of a multi-package recipe resolves to the same recipe. Missing or
  invalid build evidence stops the transaction, and configured builder trust
  policies apply.
- It leaves out each recipe's
  [build environment](../maintainer/builds.md#the-build-environment), which
  sets up the build sandbox rather than providing a tool.
- Any [bootstrap request](../maintainer/builds.md#bootstrap-requests) not
  offered by a configured catalog is skipped, matching the build itself.
- Confirmation, `--no-recommends`, `--stage`, `--dry-run`, and `--save-plan`
  all work normally. `--build-deps` cannot be combined with `--exact`,
  `--profile`, `--lock`, or `--git`.
- `--build-deps` installs against your system's current catalogs, release
  profile, freezes, facets, and publisher policies — it does not recreate the
  original historical build environment. For an exact reproduction, use
  [`cps develop`](../maintainer/builds.md#debugging-a-recipe-in-its-build-environment)
  with the archived recipe and a toolchain configuration.

</details>
