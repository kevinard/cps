# Inspect and roll back boot environments

[Documentation](../README.md) · [Setup guides](README.md)

Use `cps boot` to list environments, create named snapshots, compare roots,
roll back, and clean up space. Every command works across systemd-boot Type #1
entries, signed UKIs, and direct UEFI boot, reading `--esp` and
`--btrfs-volume` from `/etc/cps/image.kdl` by default (pass `--config` or
explicit paths offline; see [cps-boot(1)](../reference/man/cps-boot.1)).

For initial installation, see [Set up Btrfs boot environments](btrfs.md) or
[Build an offline Btrfs disk image](disk-image.md).

## On this page

- [List environments](#list-environments)
- [Manage named environments](#manage-named-environments)
- [Trials and blessing](#trials-and-blessing)
- [Roll back](#roll-back)
- [Clean up environments](#clean-up-environments)
- [Compare environments](#compare-environments)
- [The loader configuration](#the-loader-configuration)

## List environments

```sh
cps boot list
```

Environments appear newest first, marking the next-boot entry with `*`, showing
its status (`known-good`, `trial (N left)`, `auto-trial (N left)`, `exhausted`,
`retiring`, or `invalid`), ID (`cps-IMAGE-REVISION`), root identifier (`ROOT PARTUUID`, or
`ROOT` with `UUID=` / `PARTUUID=` prefixes if any entry boots by filesystem
UUID), title (`Canopa backup` for live-change backups), and optional user name.

CPS reads each `cps-*.conf` entry independently so a single damaged file never
blocks a rollback. Unreadable or duplicate-ID entries show as `invalid` (and
are ignored by `rollback`, `activate`, `rename`, and `mount`), while
destructive commands (`destroy`, `prune`, `discard-trial`) pause until you fix
or remove the broken file. Non-CPS entries in dual-boot setups are ignored.

## Manage named environments

Create a named snapshot of your running known-good root whenever you want a
checkpoint outside automatic pruning:

```sh
sudo cps boot create before-upgrade
sudo cps boot rename before-upgrade baseline
sudo mkdir /mnt/baseline
sudo cps boot mount baseline /mnt/baseline
sudo cps boot unmount baseline /mnt/baseline
sudo cps boot activate baseline
```

`create` snapshots the running root without changing what boots next (the
running root must be selected for next boot with no trial pending; names are
1–48 lowercase ASCII letters, digits, hyphens, or underscores, not starting
with `cps-`). `rename` renames an environment or names a known-good one by ID.
`mount` and `unmount` expose a read-only view of a registered root without
`/var` on Linux 5.12+ (into an empty root-owned directory). `activate NAME`
verifies and selects an existing environment for the next boot without
rebooting.

Named environments are exempt from `keep-environments` pruning. Remove them
explicitly with `sudo cps boot destroy --dry-run NAME` and
`sudo cps boot destroy NAME` once they are no longer running, selected,
mounted, or needed as a fallback.

## Trials and blessing

Staged environments boot first as a **trial** backed by their known-good
parent: two attempts by default under systemd-boot (`+2.conf`), or one attempt
via firmware `BootNext` under direct UEFI boot.

Once boot reaches `boot-complete.target`, `cps-boot-health.service` runs
`cps verify --quick --root /`. If it passes, systemd strips the boot counter
(systemd-boot), `cps-uefi-bless.service` runs `cps boot bless` (direct UEFI),
or `cps-handover-bless.service` runs `cps boot bless` (after a
[staged kernel handover](../client/system.md#switch-to-a-staged-kernel-with-handover)).
Otherwise the machine automatically returns to its previous known-good root.
While a manually staged trial is pending, system package commands refuse to
change `/` until you reboot or cancel it with `sudo cps boot discard-trial`.
Auto-staged trials created by `cps upgrade --unattended` show as `auto-trial`
in `cps boot list` and `(auto-staged)` in `cps status`, and yield automatically
to subsequent live changes or newer upgrades.
A trial prepared with `cps apply --no-select` has no boot entry until
`cps boot activate --prepared PLAN_ID` selects it (see
[Prepare a trial without selecting it](../client/system.md#prepare-a-trial-without-selecting-it)).

## Roll back

Undo the last change, or select any specific known-good environment by name or
ID:

```sh
sudo cps boot rollback
sudo cps boot activate "$environment"
```

`boot rollback` starts from your current selection (or running direct UEFI
trial). It selects the backup from before the last live change to that
environment or, if there is none, the environment a staged change replaced, and
lists the changes it undoes. After booting a backup, running it again goes back
one more change. With `live-backup=#false`, live changes leave no backup, so a
rollback can undo several at once.

Before changing boot selection, CPS verifies the target's ESP boot file
digests, Btrfs subvolume identity, image revision, and managed files (using
recorded fingerprints for speed; run `cps verify` to rehash everything). It
then updates `default` in `loader.conf` and removes `preferred` (or updates
`BootOrder` and clears `BootNext` under direct UEFI) without deleting any
environments.

## Clean up environments

Each environment keeps its Btrfs subvolume and ESP boot files until removed.
Use `sudo cps boot prune` to enforce your retention policy, or
`sudo cps boot discard-trial` to cancel a trial and remove failed ones (see
[Retention and pruning](btrfs.md#retention-and-pruning)).

## Compare environments

Compare two roots offline, or preview what a rollback or activation would
change before switching:

```sh
cps image diff base staged --paths
cps boot rollback --dry-run
cps boot activate --dry-run "$environment"
```

All three commands compare committed package state (`--paths` adds managed file
differences) and accept `--json`.

## The loader configuration

On first systemd-boot registration, CPS writes a safe default
`loader/loader.conf` (`timeout 0`, `editor no`, `auto-entries no`,
`auto-firmware no`; direct UEFI boot uses no `loader.conf`). From then on, CPS
edits only `default` and `preferred`, keeping your comments and other settings
intact. Because earlier versions ignore `preferred`, CPS requires
**systemd-boot 262 or newer** and checks the loader binaries on the ESP before
activating (run `bootctl update` if an older loader is found).

<details markdown="1">
<summary>Refused <code>loader.conf</code> settings and EFI variable overrides</summary>

CPS rejects `loader.conf` if `default` or `preferred` is duplicated,
single-quoted, uses a wildcard, or points at a non-CPS entry, or if `timeout`
is `menu-force` (`4294967295`/`4294967294`), which blocks unattended fallback.

When systemd-boot booted the host from the managed ESP, CPS also checks
`efivarfs` and stops (printing the `bootctl` command to clear it) if
`LoaderEntryPreferred`, `LoaderEntryDefault`, `LoaderConfigTimeout`, or
`LoaderConfigTimeoutOneShot` overrides CPS's selection or forces the boot menu.
`LoaderEntryOneShot` is left to the administrator.

</details>
