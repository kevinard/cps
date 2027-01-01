# Set up Btrfs boot environments

[Documentation](../README.md) · [Setup guides](README.md)

On an installed Canopa machine, `/usr`, `/etc`, and the CPS database live on
Btrfs, and the machine boots over UEFI from a VFAT EFI System Partition (ESP).
Updates that need a reboot stage into a new Btrfs snapshot and boot as a trial
first, falling back to your previous root automatically if health checks fail.

If you still need a base root, start with
[Assemble a bootable base root](boot-root.md) or write a disk image with
[`cps image disk`](disk-image.md). Once running, use
[Boot operations](boot-operations.md) for listing, naming, and rolling back
environments.

## On this page

- [Configure live system commands](#configure-live-system-commands)
- [Activating Btrfs roots](#activating-btrfs-roots)
  - [Signed UKIs for Btrfs roots](#signed-ukis-for-btrfs-roots)
  - [Measured boot and TPM-bound unlock](#measured-boot-and-tpm-bound-unlock)
  - [Verified /usr](#verified-usr)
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

System commands like `cps install` and `cps upgrade` read `/etc/cps/image.kdl`.
Add a `boot-btrfs` block beside your [publishers](../client/publishers.md) and
[mirrors](../client/mirrors.md#synchronizing-a-signed-profile):

```kdl
boot-btrfs volume="/cps" environments="/cps/@environments" esp="/efi" root-partuuid="7adff456-af50-498f-b39a-dcf87cb4a7c1" options="rw" {
    exclude-subvolume "srv/machines"
}
stage-package "system/elf-runtime"
stage-package "system/systemd"
```

Mount the Btrfs top-level subvolume (ID 5) read-write at `volume`, create a
root-owned `environments` subvolume below it, mount the ESP at `esp`, and mount
`/var` from a [shared sibling subvolume](#share-var-between-boot-environments)
(with repository caches at a stable path like `/var/lib/cps/NAME`). Any package
listed in `stage-package` always stages into a new snapshot instead of changing
`/` live.

<details markdown="1">
<summary>All <code>boot-btrfs</code> keys and packaged systemd units</summary>

| Setting | Default | Meaning |
| --- | --- | --- |
| `volume`, `environments`, `esp` | Required | Top-level Btrfs mount, root-owned environments subvolume, and writable ESP mount. |
| `root-partuuid` | None | Boot by GPT partition UUID; omit to boot by Btrfs filesystem UUID with an initramfs. |
| `options` | Empty | Extra kernel arguments. Signed UKIs add `lockdown=integrity` unless `options` names a `lockdown=` mode. |
| `kernel`, `initrd` | `boot/vmlinuz`, none | Manual boot paths (only when not using a manifest-managed kernel). |
| `uki` / `uefi` | `#false` | Boot signed UKIs via systemd-boot (`uki`) or directly from firmware (`uefi`). |
| `pcr-private-key`, `pcr-public-key` | None | PEM key pair that signs a PCR 11 policy into every UKI (see [Measured boot](#measured-boot-and-tpm-bound-unlock)). Set both, with `uki` or `uefi`. |
| `verified-usr` | `#false` | Have the kernel check every file in `/usr` as it is read (see [Verified /usr](#verified-usr)). Needs `uki` or `uefi`. |
| `tries` | `2` (`1` with `uefi`) | Trial boot attempts (1–99; direct UEFI always uses 1). |
| `keep-environments` | `3` | Unnamed known-good environments retained by pruning (1–99). |
| `auto-prune` / `live-backup` | `#true` | Automatic retention pruning and pre-live-change backup snapshots. |
| `exclude-subvolume` | | Child node naming a root-relative nested subvolume that new roots start empty. |

Packaged units in [`packaging/cps.kdl`](../../packaging/cps.kdl):
- Enabled by default: `cps-boot-health.service` (trial health check),
  `cps-finalize-trial.path` / `.service` (shutdown `/etc` merge),
  `cps-handover-bless.service` (staged kernel handover blessing).
- Opt-in: `cps-uefi-bless.service` (enable for `uefi=#true`),
  `cps-mirror-rank.timer` / `.service` (weekly mirror ranking),
  `cps-upgrade.timer` / `.service` (daily unattended upgrades, configured by `unattended-upgrade` in `image.kdl`),
  `cps-restage.timer` / `.service` (debounced re-staging after a live change discards an auto-staged trial).

</details>

## Activating Btrfs roots

Register your initial known-good root on a writable VFAT ESP running
**systemd-boot 262 or newer** (required for `preferred` in `loader.conf`). Omit
`subvol=` and `subvolid=` from the `/` line in `/etc/fstab` so each boot entry
selects its own snapshot.

For an encrypted or multi-device root (where your initramfs unlocks and finds
the filesystem by UUID), omit `--root-partuuid` — and omit `--kernel` /
`--initrd` when using a manifest-managed
[kernel package](../maintainer/systemd.md#kernel-packages):

```sh
mount -t btrfs -o subvolid=5 /dev/mapper/root /cps
cps boot activate --known-good --root /cps/@ \
    --btrfs-volume /cps --esp /efi \
    --options "rd.luks.name=$luks_uuid=root rw"
```

For a single-device GPT Btrfs partition on the same disk as the ESP, pass
`--root-partuuid "$root_partuuid"` instead. Activation marks the root with the
`user.cps.boot-environment` xattr so offline commands (`cps install --root`)
cannot accidentally mutate a registered boot environment; see
[cps-boot(1)](../reference/man/cps-boot.1) for manual boot paths and trial
activation flags.

> **Note (manual boot files):** If you don't use a `kernel-install` package,
> keep your kernel and initrd at version-independent paths (like `boot/vmlinuz`)
> rather than a release-versioned path under `usr/lib/modules/`, which stops
> matching after the first kernel upgrade.

### Signed UKIs for Btrfs roots

To boot Secure Boot–signed unified kernel images through systemd-boot, install
systemd-boot 262+, `systemd-ukify`, and `sbctl` with its `db` certificate
enrolled in firmware (keep `sbctl` state on a persistent shared mount so
snapshots never revert your keys, and sign the systemd-boot binary itself).

Pass `--uki` to `cps boot activate --known-good` and set `uki=#true` in
`boot-btrfs`. CPS builds each UKI with its root selector, subvolume ID, and
options embedded, signs and verifies it with `sbctl`, writes it to
`EFI/cps/<id>/uki.efi`, and creates a counted systemd-boot entry. Trials and
fallbacks must use the same boot type (split vs. UKI).

Upstream Linux leaves kernel lockdown off even under Secure Boot, so CPS
appends `lockdown=integrity` to every UKI and direct UEFI command line. To opt
out, name a mode in `options`: `lockdown=none` for hibernation, kernel
debugging, or unsigned self-built modules, or `lockdown=confidentiality` for a
stricter mode. Split boots (`uki=#false`) keep the command line you give them.
Under lockdown, a [staged kernel handover](../client/system.md#switch-to-a-staged-kernel-with-handover)
can only load a PE-signed `vmlinuz` through `kexec_file_load`.

### Measured boot and TPM-bound unlock

To unlock LUKS2 storage with the TPM across upgrades, trials, and fallbacks,
give CPS a host PCR key. CPS then signs a PCR 11 policy into every UKI it
builds (`ukify --pcr-private-key`), covering the kernel, initramfs, and the
command line that selects the root and its Btrfs subvolume. A UKI with any
other root selection carries no valid signature, so the TPM does not unseal.

Keep the key with the `sbctl` keys on the persistent `/var` mount, never in a
boot environment, owned and readable only by root. The public key file must
hold only that key:

```sh
install -d -m 700 /var/lib/sbctl/keys/pcr
openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 \
    -out /var/lib/sbctl/keys/pcr/private.pem
openssl pkey -in /var/lib/sbctl/keys/pcr/private.pem -pubout \
    -out /var/lib/sbctl/keys/pcr/public.pem
```

```kdl
boot-btrfs volume="/cps" environments="/cps/@environments" esp="/efi" uki=#true options="rd.luks.name=$luks_uuid=root rw" pcr-private-key="/var/lib/sbctl/keys/pcr/private.pem" pcr-public-key="/var/lib/sbctl/keys/pcr/public.pem"
```

Pass the same keys to `cps boot activate --known-good --uki` with
`--pcr-private-key` and `--pcr-public-key`. Once the signed environment has
booted with Secure Boot enforcing, enroll a recovery key and the TPM once,
binding PCR 7 (the Secure Boot policy) literally and PCR 12 to zero:

```sh
systemd-cryptenroll --recovery-key /dev/disk/by-uuid/$luks_uuid
systemd-cryptenroll --tpm2-device=auto \
    --tpm2-public-key=/var/lib/sbctl/keys/pcr/public.pem --tpm2-public-key-pcrs=11 \
    --tpm2-pcrs=7+12:sha256=0000000000000000000000000000000000000000000000000000000000000000 \
    /dev/disk/by-uuid/$luks_uuid
```

PCR 11 does not cover what systemd-stub loads from beside the UKI: `db`-signed
command-line addons, credentials, and configuration extensions on the ESP are
measured into PCR 12. An addon could append another `rootflags=` while PCR 11
and PCR 7 still match. CPS boots none of these, so PCR 12 stays zero, and
binding it refuses any boot that loads one.

The policy covers the boot phases `enter-initrd` through `ready`, so both the
initramfs and the booted system can unseal, until shutdown extends PCR 11
further. Root on a running environment can therefore unseal the volume key,
as it can already read the unlocked volume. Environments registered before the
key was configured keep their unsigned UKIs and need the recovery key.

`cps boot measurements --json` prints, for each UKI environment, the command
line, subvolume, kernel, initramfs, and UKI digests, the embedded PCR public
key, and the PCR 11 value of each phase, for a verifier to compare with a TPM
quote (see [JSON output](../reference/json.md#boot-measurements)). If the TPM
refuses to unseal, follow
[Recovery when measurements change](../developer/boot-measurements.md#recovery-when-measurements-change).

> **Warning:** A [staged kernel handover](../client/system.md#switch-to-a-staged-kernel-with-handover)
> is not measured: `kexec` keeps the running boot's PCR 11, so TPM-bound
> storage would not unlock. With a PCR key configured, `cps boot handover`
> refuses and `unattended-upgrade` cannot use `reboot "handover"`. A trial
> whose UKI carries a PCR 11 policy is refused too.

### Verified /usr

With `verified-usr=#true` in `boot-btrfs`, each environment that CPS stages gets
a read-only `/usr` whose files the kernel checks on every read. The digest that
covers them is on the command line of the signed UKI, so a file changed on the
disk, even by root, gives an I/O error instead of its contents. See
[the design](../developer/verified-usr.md) for what it does not protect.

You need:

- Secure Boot with your `sbctl` keys, and `uki=#true` or `uefi=#true`
- `mkfs.erofs` from erofs-utils on the system
- an initramfs with systemd, `mount.composefs` from composefs, and the `erofs`
  and `overlay` modules
- nothing in `/usr` that no package or trigger put there; staging lists what it
  finds

The setting applies from the next staged change on:

```sh
sudo cps upgrade --stage
```

After you reboot into it, CPS stages every change to `/usr`, and every change
that runs a trigger, for the next reboot. That includes kernel livepatches.
Changes elsewhere, such as in `/etc`, still apply live. To see which updates
don't need a reboot, run `cps upgrade --live-only --dry-run`.

If the check fails at boot, the initramfs stops in its emergency mode. A trial
that fails this way falls back once its attempts are used up.

To go back, remove the setting, stage a change and reboot.

### Direct UEFI boot for Btrfs roots

To let UEFI firmware launch signed UKIs directly without systemd-boot, boot in
UEFI mode with `efivarfs` mounted on an ESP holding no CPS systemd-boot entries.
Set `uefi=#true` in `boot-btrfs`, enable `cps-uefi-bless.service` inside the
root before bootstrapping so every snapshot inherits it, and register your
known-good root:

```sh
systemctl enable cps-uefi-bless.service
cps boot activate --known-good --uefi --root /cps/@ \
    --btrfs-volume /cps --esp /efi \
    --options "rd.luks.name=$luks_uuid=root rw"
```

Bootstrapping places the UKI first in `BootOrder`. Staged trials set `BootNext`
for a single attempt; firmware clears it on launch, so any failed boot returns
to `BootOrder` on reset. Once `boot-complete.target` succeeds,
`cps-uefi-bless.service` runs `cps boot bless` to verify the trial and promote
it to the front of `BootOrder`.

## Share /var between boot environments

Packages never ship files in `/var` and CPS keeps its database in `/.cps`, so
`/var` holds purely machine-local state (logs, databases, mirror caches). Keep
it on a sibling subvolume mounted at `/var`:

```sh
mount -t btrfs -o subvolid=5 /dev/mapper/root /cps
btrfs subvolume create /cps/@var
```

```text
# /etc/fstab in the root
UUID=0b4c6b2e-3f1d-4a8e-9c55-2d7f1e8a6b90  /     btrfs  defaults            0 0
UUID=0b4c6b2e-3f1d-4a8e-9c55-2d7f1e8a6b90  /var  btrfs  subvol=/@var,noatime 0 0
```

Every staged snapshot inherits `/etc/fstab` and mounts the same `@var` at its
empty `var/` directory, so journals from a failed trial and mirror caches under
`/var/lib/cps/` survive rollbacks and pruning. On boot, `systemd-sysusers` and
`systemd-tmpfiles` populate whatever directories the booted environment needs.

> **Warning:** Keep `/var` as a sibling subvolume, not a nested subvolume
> inside the root or in `exclude-subvolume` (CPS rejects both).

## Health checks and shared state

`cps-boot-health.service` runs `cps verify --quick --root /` before
`boot-complete.target`, and a trial is blessed only if it succeeds. To gate
blessing on your own services too, add a drop-in at
`/etc/systemd/system/cps-boot-health.service.d/readiness.conf`:

```ini
[Unit]
Wants=canopa-app.service
After=canopa-app.service

[Service]
ExecStartPost=/usr/local/libexec/canopa-check-readiness
TimeoutStartSec=90s
```

Keep shared data in `/var` or external databases backward-compatible until a
trial is blessed — rolling back restores the root and packages, not shared
application data.

## Merging /etc at shutdown

When a trial is staged, CPS records a hash-only baseline of `/etc` (never
storing password hashes) and arms `cps-finalize-trial.service`. On clean
shutdown (`systemctl reboot`), it three-way merges `/etc` edits made after
staging into the trial atomically and sets conflicts aside for review (see
[Local changes before the reboot](../client/system.md#local-changes-before-the-reboot)).

If a crash or forced reboot skips shutdown, the trial's health check fails so
it is never blessed; if the merge itself fails, CPS cancels the trial so you
cannot get locked out of a new user or password. If your ESP or Btrfs top-level
mount is not part of `local-fs.target`, keep them mounted during shutdown with
`/etc/systemd/system/cps-finalize-trial.service.d/mounts.conf`:

```ini
[Unit]
RequiresMountsFor=/efi /cps
```

If you boot the fallback manually while a trial is still pending, run
`sudo cps boot finalize-trial --arm` to re-arm the merge for the next shutdown.

## Backups before live changes

Before applying a live change to `/`, CPS snapshots the running root into an
unselected known-good entry titled `Canopa backup` (unless `live-backup=#false`).
If a live update misbehaves, return to the backup and reboot:

```sh
sudo cps boot rollback
sudo systemctl reboot
```

Backups count toward `keep-environments` and each keeps its own ESP boot files.
CPS never prunes the backup from before the last change, nor the one from before
the latest upgrade, so small changes made after an upgrade don't push it out.
If ESP space runs low, run `sudo cps boot prune`, reduce `keep-environments`,
or set `live-backup=#false`.

## Nested subvolumes

Btrfs snapshots turn nested subvolumes into empty placeholder directories. With
a shared `/var`, systemd's `/var/lib/machines` and `/var/lib/portables` live
outside the root and need no configuration.

For nested subvolumes elsewhere in the root, CPS automatically excludes
`var/lib/machines` and `var/lib/portables`; add others with `exclude-subvolume`
in `boot-btrfs` (or `--exclude-subvolume` on `boot capture` / `boot stage`) so
new roots receive an empty directory with matching permissions. Any unexcluded
nested subvolume is rejected, and `boot destroy` / `prune` refuse to delete a
root that still contains nested subvolumes.

## Capturing a running Btrfs root

To plan, inspect, or edit an upgrade offline before touching boot selection,
capture a verified read-only snapshot onto a sibling subvolume (such as under
`/var`), save and fetch a plan, and stage it into a writable snapshot:

```sh
cps boot capture --source / --output /var/lib/cps/captures/before-upgrade
cps upgrade --root /var/lib/cps/captures/before-upgrade/root \
    -n --save-plan /scratch/upgrade.json
cps fetch --root /var/lib/cps/captures/before-upgrade/root /scratch/upgrade.json
cps boot stage --source /var/lib/cps/captures/before-upgrade/root \
    --output /var/lib/cps/captures/trial /scratch/upgrade.json
```

You can inspect `trial/root/` or change it with commands that take `--root`,
such as `cps config resolve`, then activate it with `cps boot activate`. Remove
old captures with `btrfs subvolume delete CAPTURE/root && rmdir CAPTURE`.

## Reclaiming old Btrfs environments

Remove a specific obsolete environment once its replacement is running cleanly
(unmount the old root first):

```sh
cps boot list
sudo cps boot destroy --dry-run "$old_id"
sudo cps boot destroy "$old_id"
```

`boot destroy` refuses to delete the running root, mounted roots, active
trials, the selected known-good environment, the loader default, or a required
fallback. Removal runs in two phases (renaming the entry to `.cps-destroy`
before deleting the subvolume); if interrupted, `boot list` shows `retiring` —
simply re-run `boot destroy`.

> **Note (default subvolume):** Btrfs refuses to delete its filesystem default
> subvolume (often an installation's original `@`). Switch the default to
> top-level ID 5 with `btrfs subvolume set-default 5 /cps` and retry; CPS boot
> entries always specify `subvolid=` explicitly.

### Retention and pruning

Run `sudo cps boot prune` (with `--dry-run` to preview, or `--keep N`, 1–99, to
override `keep-environments`) to clean up interrupted `.cps-destroy` records,
failed or abandoned trials, and unnamed known-good environments older than
`keep-environments`. The running and selected environments, their fallbacks,
the [backups](#backups-before-live-changes) from before the last change and the
latest upgrade, and [named environments](boot-operations.md#manage-named-environments) are never
removed automatically.

With `auto-prune=#true` (the default), system commands prune automatically
before staging and around live backups, and `cps boot bless` prunes after
promoting a trial. Prune refuses to run while a trial is pending and exits with
status `1` if any individual removal fails.

### Discarding a trial

To cancel a pending or running trial and remove failed/abandoned trials without
touching known-good environments, run `sudo cps boot discard-trial`. It
restores the known-good fallback first (leaving `/` intact if you are currently
running the trial until you reboot) and exits with status `1` if any trial
removal fails.

### Free space checks

Before staging or activating, CPS checks both Btrfs free space (payloads,
prepared kernel/initramfs artifacts, plus a 32 MiB reserve) and ESP free space
(new boot files rounded up to FAT clusters plus a 1 MiB margin), failing early
with a hint to run `cps boot prune` if space is tight.

## Testing in a VM

Exercise Btrfs capture, staging, activation, blessing, and rollback safely in
QEMU using the
[Btrfs VM tests](../developer/boot-tests.md#btrfs-snapshot-and-boot-tests)
(supporting `CPS_VM_BTRFS_HEALTH_FAIL=readiness`, `CPS_VM_BTRFS_DESTROY=1`,
`CPS_VM_BTRFS_DESTROY_FAILED=1`, and `CPS_VM_STAGED_TRANSACTIONS=1`).
