# Set up Btrfs boot environments

[Documentation](../README.md) · [Setup guides](README.md)

On an installed Canopa machine, `/usr`, `/etc`, and the CPS database live on
Btrfs, and the machine boots over UEFI from a VFAT EFI System Partition (ESP).
Whenever a package change needs a reboot, CPS snapshots the running root into a
new boot environment and boots it as a trial first — falling back to your
previous root automatically if anything goes wrong.

If you still need a base root to boot from, start with
[Assemble a bootable base root](boot-root.md) or write a disk image with
[`cps image disk`](disk-image.md). Once your machine is running, see
[Boot operations](boot-operations.md) for listing, naming, and rolling back
environments.

## On this page

- [Configure live system commands](#configure-live-system-commands)
- [Activating Btrfs roots](#activating-btrfs-roots)
  - [Signed UKIs for Btrfs roots](#signed-ukis-for-btrfs-roots)
  - [Direct UEFI boot for Btrfs roots](#direct-uefi-boot-for-btrfs-roots)
- [Share /var between boot environments](#share-var-between-boot-environments)
- [Health checks and shared state](#health-checks-and-shared-state)
- [Merging /etc at shutdown](#merging-etc-at-shutdown)
- [Backups before live changes](#backups-before-live-changes)
- [Nested subvolumes](#nested-subvolumes)
- [Capturing a running Btrfs root](#capturing-a-running-btrfs-root)
- [Reclaiming old Btrfs environments](#reclaiming-old-btrfs-environments)
  - [Retention and pruning](#retention-and-pruning)
  - [Discarding a trial](#discarding-a-trial)
  - [Free space checks](#free-space-checks)
- [Testing in a VM](#testing-in-a-vm)

## Configure live system commands

Running-system commands like `cps install` and `cps upgrade` read
`/etc/cps/image.kdl`. Add a `boot-btrfs` block there alongside your
[publishers](../client/publishers.md) and
[mirrors](../client/mirrors.md#synchronizing-a-signed-profile):

```kdl
boot-btrfs volume="/cps" environments="/cps/@environments" esp="/efi" root-partuuid="7adff456-af50-498f-b39a-dcf87cb4a7c1" options="rw" {
    exclude-subvolume "srv/machines"
}
stage-package "system/elf-runtime"
stage-package "system/systemd"
```

Replace `root-partuuid` and `stage-package` with your real values. Mount the
Btrfs top-level subvolume (ID 5) at `volume`, create a root-owned
`environments` subvolume underneath it, mount your ESP at `esp`, and mount
`/var` from a [shared sibling subvolume](#share-var-between-boot-environments)
(keeping repository caches at a stable path like `/var/lib/cps/NAME`).

Any package named by `stage-package` always stages into a new boot environment
instead of changing `/` live. CPS already stages boot-critical paths, packages
with `requires-reboot`, and boot triggers automatically.

<details markdown="1">
<summary>All <code>boot-btrfs</code> settings and packaged systemd units</summary>

| Setting | Default | Meaning |
| --- | --- | --- |
| `volume` | Required | Read-write mount point of the Btrfs top-level subvolume (ID 5). |
| `environments` | Required | Root-owned subvolume under `volume` holding staged roots and backups. |
| `esp` | Required | Writable mount point of the EFI System Partition. |
| `root-partuuid` | None | Boot by GPT partition UUID. Omit to boot by Btrfs filesystem UUID with an initramfs. |
| `options` | Empty | Extra kernel arguments for this machine. |
| `kernel`, `initrd` | `boot/vmlinuz`, none | Manual boot file paths (only for images without a manifest-managed kernel). |
| `uki` | `#false` | Boot [signed UKIs](#signed-ukis-for-btrfs-roots) via systemd-boot. |
| `uefi` | `#false` | Boot signed UKIs [directly from UEFI](#direct-uefi-boot-for-btrfs-roots). |
| `tries` | `2` (`1` with `uefi`) | Trial boot attempts (1 to 99; direct UEFI always uses 1). |
| `keep-environments` | `3` | Unnamed known-good environments retained by pruning (1 to 99). |
| `auto-prune` | `#true` | Prune old unnamed environments automatically before staging and after blessing. |
| `live-backup` | `#true` | Take a backup snapshot before each live change. |
| `exclude-subvolume` | | Child node naming a root-relative nested subvolume that new roots start empty (repeatable). |

The [CPS package](../../packaging/cps.kdl) ships these systemd units:

| Unit | Enabled by default | Role |
| --- | --- | --- |
| [`cps-boot-health.service`](../../packaging/systemd/cps-boot-health.service) | Yes | Runs `cps verify --quick --root /` before `boot-complete.target`. |
| [`cps-finalize-trial.path`](../../packaging/systemd/cps-finalize-trial.path) / [`.service`](../../packaging/systemd/cps-finalize-trial.service) | Yes | Merges `/etc` changes into a staged trial at shutdown. |
| [`cps-handover-bless.service`](../../packaging/systemd/cps-handover-bless.service) | Yes | Runs `cps boot bless` after a [staged kernel handover](../client/system.md#switch-to-a-staged-kernel-with-handover). |
| [`cps-uefi-bless.service`](../../packaging/systemd/cps-uefi-bless.service) | No | Runs `cps boot bless` for direct UEFI boot (enable when `uefi=#true`). |
| [`cps-mirror-rank.timer`](../../packaging/systemd/cps-mirror-rank.timer) / [`.service`](../../packaging/systemd/cps-mirror-rank.service) | No | Weekly mirror ranking (`cps publisher mirror rank`). |

</details>

## Activating Btrfs roots

Before CPS can stage upgrades, register your initial known-good root on the
ESP. You need a writable VFAT ESP running **systemd-boot 262 or newer** (for
the `preferred` key in `loader.conf`), and an `/etc/fstab` whose `/` line omits
`subvol=` and `subvolid=` so each snapshot boots from its own subvolume ID.

### Boot by Btrfs filesystem UUID (encrypted or multi-device roots)

When your initramfs unlocks or assembles the filesystem (for example LUKS2 with
`sd-encrypt`), omit `--root-partuuid` and let CPS boot by Btrfs filesystem
UUID. With a manifest-managed
[kernel package](../maintainer/systemd.md#kernel-packages), omit `--kernel`
and `--initrd` too:

```sh
mount -t btrfs -o subvolid=5 /dev/mapper/root /cps
cps boot activate --known-good --root /cps/@ \
    --btrfs-volume /cps --esp /efi \
    --options "rd.luks.name=$luks_uuid=root rw"
```

Put the same `options` in `boot-btrfs` and omit `root-partuuid` there.

### Boot by GPT partition UUID (single-device Btrfs)

For a plain GPT Btrfs partition on the same disk as the ESP, pass
`--root-partuuid`:

```sh
mount -t btrfs -o subvolid=5 "/dev/disk/by-partuuid/$root_partuuid" /mnt/cps-volume
cps boot activate --known-good --root /mnt/cps-volume/@ \
    --btrfs-volume /mnt/cps-volume --esp /efi --root-partuuid "$root_partuuid"
cps boot list --esp /efi
```

To activate a manually staged trial later, run `cps boot activate` without
`--known-good` (it gets 2 attempts unless you pass `--tries`), and roll back
with `cps boot rollback --esp /efi --btrfs-volume /mnt/cps-volume`.

<details markdown="1">
<summary>Details: manual boot files, automounted ESPs, and root registration marks</summary>

- **Manual boot files:** If you don't use a `kernel-install` package, keep the
  kernel and initrd at version-independent paths (such as `boot/vmlinuz` and
  `boot/cps-initramfs.img`) and pass them with `--kernel` / `--initrd` and in
  `boot-btrfs`. Never use a release-versioned path like
  `usr/lib/modules/$(uname -r)/vmlinuz`, which breaks after the first kernel
  upgrade.
- **Sector sizes and automounts:** CPS reads GPT tables using the disk's
  logical block size (512-byte or 4Kn) and reads only the primary GPT on a
  running system so grown disks keep working (`cps image disk` checks both
  copies). Automounted ESPs (`systemd-gpt-auto-generator` or
  `x-systemd.automount`) are triggered and held open during operations.
- **Root protection (`user.cps.boot-environment`):** Activation stamps the root
  with `user.cps.boot-environment` so offline commands (`cps install --root`,
  `cps apply --root`) cannot accidentally modify a registered root. Change
  registered roots with system commands or stage a snapshot via
  `cps boot stage` (which clears the inherited mark on its new copy). Retrying
  an interrupted activation finishes registration idempotently.
  ([Btrfs ioctl docs](https://btrfs.readthedocs.io/en/stable/btrfs-ioctl.html))

</details>

### Signed UKIs for Btrfs roots

To boot Secure Boot–signed unified kernel images through systemd-boot, install
systemd-boot 262+, `systemd-ukify`, and `sbctl` with its `db` certificate
enrolled in firmware ([`sbctl(8)`](https://man.archlinux.org/man/sbctl.8.en)).
Sign your systemd-boot binary with that key, and keep `sbctl`'s state on a
persistent shared mount so root snapshots and rollbacks never revert your keys.

Add `--uki` when bootstrapping `--known-good` (and on manual trial activations)
and set `uki=#true` in `boot-btrfs`. CPS builds each UKI with the root
selector, subvolume ID, and kernel options embedded, signs and verifies it with
`sbctl`, stores it at `EFI/cps/<id>/uki.efi`, and points a counted entry at it
([`systemd-stub`](https://www.freedesktop.org/software/systemd/man/262/systemd-stub.html)).
Trials and fallbacks must use the same boot type (split vs. UKI).

### Direct UEFI boot for Btrfs roots

You can skip systemd-boot altogether and let UEFI firmware boot signed UKIs
directly. Boot in UEFI mode with `efivarfs` mounted on an ESP that has no CPS
systemd-boot entries (entries for other OSes or recovery UKIs can coexist).

Set `uefi=#true` in `boot-btrfs` (which selects signed UKIs and 1 trial
attempt), enable `cps-uefi-bless.service` inside the root so every snapshot
inherits it, and register your known-good root:

```sh
systemctl enable cps-uefi-bless.service
cps boot activate --known-good --uefi --root /cps/@ \
    --btrfs-volume /cps --esp /efi \
    --options "rd.luks.name=$luks_uuid=root rw"
```

Bootstrapping puts your UKI first in `BootOrder`. Staged trials set only
`BootNext` (consumed by firmware on launch, so any failed boot falls back on
reset — [UEFI Boot Manager spec](https://uefi.org/specs/UEFI/2.11/03_Boot_Manager.html)).
After a healthy boot reaches `boot-complete.target`, `cps-uefi-bless.service`
runs `cps boot bless` to verify the trial (`verify --quick` semantics), its
fallback, and `BootCurrent`, move it to the front of `BootOrder`, and run
automatic pruning.

<details markdown="1">
<summary>Direct UEFI boot details</summary>

- Pass `--uefi` for manual trial activation. `boot list`, `rollback`,
  `destroy`, and `prune` detect direct UEFI mode automatically when the ESP is
  mounted.
- CPS recognizes its firmware options by what they boot (ESP partition +
  `\EFI\cps\ID\uki.efi`), tolerating firmware tweaks to device paths or
  attributes. It stops safely if two options boot the same UKI or if an
  unrelated `BootNext` conflicts.
- After a failed trial boots the fallback, either stage a new change or run
  [`cps boot discard-trial`](#discarding-a-trial) to clean up.

</details>

## Share /var between boot environments

Because packages never ship files in `/var` and CPS stores its database in
`/usr/lib/sysimage/cps`, `/var` contains only machine state (logs, databases,
mirror caches). Put it on a sibling subvolume so logs and caches survive
upgrades, rollbacks, and pruning:

```sh
mount -t btrfs -o subvolid=5 /dev/mapper/root /cps
btrfs subvolume create /cps/@var
```

Add both mounts to `/etc/fstab` (using the UUID from `blkid`, with no subvolume
selector on `/`):

```text
# /etc/fstab in the root
UUID=0b4c6b2e-3f1d-4a8e-9c55-2d7f1e8a6b90  /     btrfs  defaults            0 0
UUID=0b4c6b2e-3f1d-4a8e-9c55-2d7f1e8a6b90  /var  btrfs  subvol=/@var,noatime 0 0
```

Every staged snapshot inherits `/etc/fstab` and mounts the same `@var` at its
empty `var/` directory. On boot, `systemd-sysusers` and `systemd-tmpfiles`
create whatever directories the booted environment's packages declare.

> **Warning:** Keep `/var` as a sibling subvolume, not a nested subvolume
> inside the root or listed in `exclude-subvolume` (CPS rejects both). Keeping
> `/var` as an ordinary directory inside the root works, but snapshots then
> duplicate `/var` and rollbacks revert your logs and databases.

<details markdown="1">
<summary>How /var behaves during staging, rollback, pruning, and mirror caching</summary>

- **Staging:** Snapshots do not cross mounts, so the staged root sees an empty
  `var/`. CPS defers `/var` `tmpfiles.d` rules to boot and confines triggers
  away from `/var`.
- **Rollback:** The fallback mounts the same `/var`, keeping `/var/log/journal`
  from failed trials (`journalctl --list-boots`, `journalctl -b -1`).
- **Pruning:** Destroying an old environment deletes only its root subvolume;
  clean up unused `/var` directories by hand when no longer needed.
- **Mirror caches (`/var/lib/cps/NAME`):** Caches hold persistent TUF replay
  state and content-addressed payloads shared safely by all environments. Pass
  `--keep-image` (or `--system-config`) when running
  [`cps repo prune-cache`](../client/mirrors.md) manually so you don't drop
  payloads another environment needs for offline repair.

</details>

## Health checks and shared state

`cps-boot-health.service` runs `cps verify --quick --root /` before
`boot-complete.target`, and a trial is blessed only when it passes.

To gate blessing on your own services too, add a systemd drop-in at
`/etc/systemd/system/cps-boot-health.service.d/readiness.conf`:

```ini
[Unit]
Wants=canopa-app.service
After=canopa-app.service

[Service]
ExecStartPost=/usr/local/libexec/canopa-check-readiness
TimeoutStartSec=90s
```

Keep the check bounded and exit nonzero if the service is unhealthy — systemd
marks the health service failed and leaves the trial unblessed.

> **Shared data note:** Rolling back restores the root and its packages, not
> data in shared `/var`, sibling subvolumes, or external databases. Keep
> application data formats backward-compatible until the trial is blessed, or
> coordinate backups with your upgrade.

## Merging /etc at shutdown

A staged trial is snapshotted at staging time, so any `/etc` edits you make
before rebooting (like changing a password or adding a user) aren't in it yet.
When you shut down cleanly, `cps-finalize-trial.service` runs
`cps boot finalize-trial` to merge those local `/etc` changes into the trial
automatically — see
[Local changes before the reboot](../client/system.md#local-changes-before-the-reboot)
for conflict rules.

If your ESP or Btrfs top-level volume is not part of `local-fs.target`, make
sure they stay mounted until `cps-finalize-trial.service` finishes by adding
`/etc/systemd/system/cps-finalize-trial.service.d/mounts.conf`:

```ini
[Unit]
RequiresMountsFor=/efi /cps
```

<details markdown="1">
<summary>How shutdown /etc merging stays safe across crashes and failures</summary>

- **Hash-only base:** Staging records file metadata/digests and per-record
  hashes for account databases (never storing password hashes), streaming
  regular files without buffering them in memory. Account databases over 16 MiB
  stop the merge. Once the trial runs, the next system command drops the base.
- **Atomic swap & idempotency:** `finalize-trial` builds the merged tree
  (cloning unchanged trial files and copying local edits with metadata, xattrs,
  and hard links), records pending proposals and saved copies, swaps `/etc` in
  with `RENAME_EXCHANGE`, updates the base, and writes `etc-merge.json`. You
  can run it manually before rebooting; shutdown then merges only later edits.
- **Crash or merge-failure safety:** System-staged trials carry an
  `etc-merge-required` marker so a trial booted after a crash or forced reboot
  fails `cps verify --quick` and is never blessed (`boot stage` / `boot
  activate` run by hand do not require it). If the merge itself fails, CPS
  leaves the trial's `/etc` untouched and cancels the trial (like `rollback`)
  so you cannot get locked out of a new password or user.
- **Re-arming:** `/run/cps/finalize-trial` lasts one boot. If you boot the
  fallback manually while a trial is still pending, run
  `sudo cps boot finalize-trial --arm` to request the merge at the next
  shutdown. Cancelled, rolled-back, or discarded trials are skipped, and
  mounts/nested subvolumes inside `/etc` (and `/var`) are left alone.

</details>

## Backups before live changes

Before applying a live change to `/`, CPS automatically saves the running root
as an unselected known-good snapshot titled `Canopa backup` (unless
`live-backup=#false`). If a live update breaks something, pick the backup from
the boot menu or activate it and reboot:

```sh
sudo cps boot list
sudo cps boot activate "$backup_id"
```

<details markdown="1">
<summary>Backup details and ESP space</summary>

- CPS takes a read-only snapshot at `environments/backup-IMAGE-REVISION/root`,
  gives it a fresh image ID, verifies it (`verify --quick` semantics),
  registers it without changing `loader.conf` or `BootOrder`, and makes it
  writable so it boots normally when chosen.
- Retries at the same revision (e.g., after `cps abort`) reuse the existing
  backup. `resume`, `repair`, and `revert` take no backup.
- Backups count toward `keep-environments` and each keeps its own copy of boot
  files on the ESP (CPS never shares ESP files between entries). With
  `auto-prune`, CPS prunes before and after each backup; if ESP space still
  runs short, the live change stops safely before writing anything. Run
  `cps boot prune`, lower `keep-environments`, or set `live-backup=#false`.

</details>

## Nested subvolumes

Btrfs snapshots stop at nested subvolumes, leaving empty placeholder
directories behind. With a [shared `/var`](#share-var-between-boot-environments),
systemd's `/var/lib/machines`, `/var/lib/portables`, and container subvolumes
live inside `@var` and need no extra setup.

If you keep nested subvolumes elsewhere in the root:

- CPS automatically excludes `var/lib/machines` and `var/lib/portables`.
- List any others with `exclude-subvolume` in `boot-btrfs` (or
  `--exclude-subvolume` on `boot capture` / `boot stage`). New roots get an
  empty directory copying the source's mode, owner, and timestamps (not
  extended attributes). To share data across environments instead, make it a
  sibling subvolume mounted in `/etc/fstab`.
- Any unexcluded nested subvolume — or an excluded path containing managed
  files, CPS state, or `var` — is rejected. `boot destroy` and `prune` also
  refuse to remove roots that still contain nested subvolumes.

## Capturing a running Btrfs root

To plan, inspect, or edit an upgrade completely offline before touching boot
selection, capture a read-only baseline onto a writable sibling subvolume (such
as under `/var`):

```sh
cps boot capture --source / --output /var/lib/cps/captures/before-upgrade
cps upgrade --root /var/lib/cps/captures/before-upgrade/root \
    -n --save-plan /scratch/upgrade.json
cps fetch --root /var/lib/cps/captures/before-upgrade/root /scratch/upgrade.json
```

Then apply the saved plan into a new writable snapshot with `boot stage`:

```sh
cps boot stage --source /var/lib/cps/captures/before-upgrade/root \
    --output /var/lib/cps/captures/trial /scratch/upgrade.json
```

You can now inspect `trial/root/` or run offline-only commands like
`cps config resolve --root`, then activate it with `cps boot activate`.

<details markdown="1">
<summary>Capture and staging details</summary>

- `boot capture` holds the shared CPS image lock for a consistent point-in-time
  snapshot (with empty `var/`), handles nested subvolumes, verifies the image
  and catalog archives, and marks the capture read-only with the same image ID
  and revision ([Btrfs subvolumes](https://btrfs.readthedocs.io/en/latest/Subvolumes.html)).
- `boot stage` checks free space, applies the plan in a private snapshot,
  prepares the kernel, assigns a fresh image ID recording its parent, verifies
  the result, and publishes `trial/root/` writable (deleting the private
  snapshot on failure).
- Both commands need Btrfs subvolume privileges. Remove a finished capture with
  `btrfs subvolume delete CAPTURE/root && rmdir CAPTURE` (an abrupt crash can
  leave a `.cps-capture-*` directory).

</details>

## Reclaiming old Btrfs environments

Remove a specific obsolete environment once its replacement is running cleanly
(unmount the old root first):

```sh
cps boot list --esp /efi
cps boot destroy --esp /efi --btrfs-volume /mnt/cps-volume --dry-run "$old_id"
cps boot destroy --esp /efi --btrfs-volume /mnt/cps-volume "$old_id"
```

When `--esp` and `--btrfs-volume` are omitted, `boot list`, `activate`,
`rollback`, and `destroy` read them from `/etc/cps/image.kdl` (or `--config`).

> **Note (default subvolume):** Btrfs will not delete its filesystem default
> subvolume (often an installation's original `@`). If `destroy` or `prune`
> reports this, set the default to top-level ID 5 with
> `btrfs subvolume set-default 5 /mnt/cps-volume` and retry. CPS boot entries
> always select their subvolume explicitly.

<details markdown="1">
<summary>Destruction guards and crash recovery</summary>

- `boot destroy` refuses to delete the running root, mounted roots, roots with
  nested subvolumes/mounts, active trials with attempts left, the selected
  known-good environment, the loader's default, or the recorded fallback of the
  running or selected environment.
- Removal runs in two phases: CPS renames the boot entry to `.cps-destroy`,
  deletes the verified Btrfs subvolume by ID, and then removes the ESP boot
  files and `.cps-destroy` marker. Interrupted removals show as `retiring` in
  `boot list` — rerun the same command to finish. (If Btrfs refuses to delete a
  systemd-boot root, CPS restores its entry so it stays bootable.)
  ([`btrfs-subvolume`](https://btrfs.readthedocs.io/en/latest/btrfs-subvolume.html))

</details>

### Retention and pruning

Run `cps boot prune` to enforce `keep-environments` across all environments
(pass `--keep N`, 1 to 99, to override it once):

```sh
cps boot prune --dry-run
cps boot prune
```

Prune never touches protected roots (running, next-boot, loader default,
fallbacks, or selected/running trials) or
[named environments](boot-operations.md#manage-named-environments). From the
rest, oldest first, it finishes interrupted `.cps-destroy` cleanups, removes
failed and abandoned trials, and removes unnamed known-good environments older
than `keep-environments`. Prune refuses to run while a trial is pending, and
exits with status 1 if any individual removal fails (continuing with the rest).

With `auto-prune=#true` (the default), system commands prune before staging and
around live backups, and `cps boot bless` prunes after promoting a trial —
warning on errors without blocking the transaction. (Even with
`auto-prune=#false`, staging still cleans failed and abandoned trials.) Pruning
also cleans empty `upgrade-*`, `backup-*`, and `named-*` directories and
unlocked abandoned `.cps-capture-*` directories while keeping an interrupted
activation's `upgrade-*/root` trial so retries can resume it.

### Discarding a trial

To cancel a staged or running trial and remove failed/abandoned trials without
touching known-good environments:

```sh
sudo cps boot discard-trial
```

If a trial is selected for the next boot (including direct UEFI `BootNext`),
CPS restores its fallback first. If you are currently running the trial, CPS
selects the fallback and leaves `/` untouched until you reboot. If any trial
removal fails, CPS reports each failure and exits with status 1.

### Free space checks

Before staging or activating, CPS checks space early and suggests
`cps boot prune` if storage is low:

- **Btrfs (`statvfs(3)`):** Requires room for payloads, prepared kernel
  artifacts (counted twice when written into the root and copied into image
  state, estimating generated initramfs size from the current or largest
  `initrd`), plus a 32 MiB reserve. Check `btrfs filesystem usage` if Btrfs
  metadata chunks run tight.
- **ESP:** Requires room for new boot files (kernel/initramfs or UKI, entry,
  and temporary `loader.conf`, rounded up to FAT clusters) plus a 1 MiB margin
  (ignoring files already in place from an interrupted attempt). Applies to
  live backups as well.

## Testing in a VM

Exercise Btrfs capture, staging, activation, blessing, and rollback in QEMU
with the [Btrfs VM tests](../developer/boot-tests.md#btrfs-snapshot-and-boot-tests):

| Setting | Scenario |
| --- | --- |
| `CPS_VM_BTRFS_HEALTH_FAIL=readiness` | Healthy image whose readiness probe fails on both trial boots, leaving the trial unblessed. |
| `CPS_VM_BTRFS_DESTROY=1` | Destruction guards, default-subvolume refusal recovery, injected cleanup failure, and fallback boot (needs a C compiler). |
| `CPS_VM_BTRFS_HEALTH_FAIL=1` + `CPS_VM_BTRFS_DESTROY_FAILED=1` | Discard an exhausted trial with damaged managed files. |
| `CPS_VM_STAGED_TRANSACTIONS=1` | Freeze, unfreeze, and update a private staged root before first activation. |
