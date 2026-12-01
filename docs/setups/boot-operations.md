# Inspect and roll back boot environments

[Documentation](../README.md) · [Setup guides](README.md)

Once your EFI System Partition (ESP) holds CPS boot entries, use `cps boot` to
list environments, create named snapshots, compare roots, roll back, and free
space. The same commands work across systemd-boot Type #1 entries, signed UKIs,
and direct UEFI boot.

For initial setup, see [Set up Btrfs boot environments](btrfs.md) or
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

By default, `cps boot` reads `--esp` and `--btrfs-volume` from `/etc/cps/image.kdl`
(pass `--config PATH` for another file, or `--esp` / `--btrfs-volume` directly
offline). Environments appear newest first:

| Column | Meaning |
| --- | --- |
| `DEFAULT` | `*` marks the environment selected for the next boot. |
| `STATUS` | `known-good`, `trial (N left)`, `exhausted`, `retiring` (interrupted removal), or `invalid` (unreadable entry file). |
| `ID` | `cps-IMAGE-REVISION`, from the root's image UUID and revision. |
| `ROOT PARTUUID` / `ROOT` | Partition UUID (`ROOT PARTUUID`), or `ROOT` with `UUID=` / `PARTUUID=` prefixes if any entry boots by Btrfs filesystem UUID. |
| `TITLE` | Entry title, including the kernel release for managed kernels. Live-change backups are titled `Canopa backup`. |
| `NAME` | User-assigned name, or `-` if unnamed. |

Every CPS entry carries `# cps-boot-entry-version 1` and the SHA-256 digests of
its boot files, which CPS re-verifies before using it as a fallback or rollback
target.

### Unreadable entries

CPS reads each `cps-*.conf` file independently so one broken file never blocks
an emergency rollback. Corrupted or duplicate-ID entries show as `invalid`
(with the reason on stderr and in `--json`'s `invalid` field).

`rollback`, `activate`, `rename`, and `mount` skip invalid entries and keep
working on the healthy ones. Destructive commands (`destroy`, `prune`,
`discard-trial`) refuse to run until you repair or delete the broken entry, and
activation refuses to reuse an ID claimed by an invalid file. Non-CPS entries
(such as another OS in dual-boot) are ignored.

## Manage named environments

Snapshot the running known-good root under a memorable name whenever you want a
checkpoint that automatic pruning will keep:

```sh
sudo cps boot create before-upgrade
sudo cps boot rename before-upgrade baseline
sudo mkdir /mnt/baseline
sudo cps boot mount baseline /mnt/baseline
sudo cps boot unmount baseline /mnt/baseline
sudo cps boot activate baseline
```

- `create NAME` snapshots the running known-good root (which must be selected
  for next boot with no trial pending) without changing what boots next. Names
  are 1–48 lowercase ASCII letters, digits, hyphens, or underscores, starting
  with a letter or digit and not starting with `cps-`.
- `rename` renames a named environment or names a known-good environment by ID
  (the ID continues to work too).
- `mount` / `unmount` expose a read-only view of a registered root without
  `/var` (requires Linux 5.12+, an existing empty root-owned mount point with a
  root-owned parent). `unmount` matches strictly by subvolume so it still works
  even if the root fails `mount` checks.
- `activate NAME` verifies and selects an existing known-good environment for
  the next boot without rebooting (`--dry-run` previews changes; use
  `activate --root` to publish a freshly staged root from `boot stage`).

Named environments are exempt from `keep-environments` pruning. Remove one
explicitly with `sudo cps boot destroy --dry-run NAME` and
`sudo cps boot destroy NAME` once it is no longer running, selected, mounted,
or needed as a fallback.

## Trials and blessing

Staged environments always boot first as a **trial** backed by their parent
**fallback**:

- **systemd-boot:** Uses a counted entry like `cps-IMAGE-REVISION+2.conf` (2
  attempts by default, configurable 1–99 via `--tries` or `tries`), falling
  back automatically once attempts reach zero.
- **Direct UEFI:** Sets firmware `BootNext` for 1 attempt; firmware clears it
  on launch, so any reset falls back to `BootOrder`.

When a trial reaches `boot-complete.target`, `cps-boot-health.service` runs
`cps verify --quick --root /`. If healthy, systemd strips the counter (under
systemd-boot), `cps-uefi-bless.service` runs `cps boot bless` (under direct
UEFI), or `cps-handover-bless.service` runs `cps boot bless` (after a
[staged kernel handover](../client/system.md#switch-to-a-staged-kernel-with-handover),
also running automatic pruning). Install the units via
[`system/cps`](../../packaging/cps.kdl); see
[systemd boot assessment](https://systemd.io/AUTOMATIC_BOOT_ASSESSMENT/).

While a trial is pending, system package commands refuse to change `/` — either
reboot into the trial (clean shutdown
[merges `/etc` edits](btrfs.md#merging-etc-at-shutdown) into it) or cancel it
with `sudo cps boot discard-trial`.

## Roll back

Switch back to the recorded fallback of your current selection (or running
direct UEFI trial), or pick any known-good environment by name or ID:

```sh
sudo cps boot rollback
sudo cps boot activate "$environment"
```

Before switching, CPS verifies the target's ESP boot file digests, Btrfs
filesystem and subvolume identity, image ID/revision, managed files (via
recorded fingerprints; run `cps verify` for a full rehash), and for `PARTUUID`
entries that the Btrfs partition matches the ESP's GPT disk. For live backups,
it clears any leftover read-only flag.

CPS then updates `default` in `loader.conf` and drops `preferred` (or, under
direct UEFI, clears `BootNext`, marks the trial exhausted, and moves the target
to the front of `BootOrder`). No environments are deleted.

## Clean up environments

Each environment keeps its root subvolume and ESP boot files until pruned. CPS
checks ESP space (with a 1 MiB margin) before copying boot files and suggests
`cps boot prune` if space runs short. See
[Retention and pruning](btrfs.md#retention-and-pruning) for `cps boot prune`,
automatic pruning, and `cps boot discard-trial`.

## Compare environments

Compare two roots offline — or preview a rollback or activation before making
it active:

```sh
cps image diff base staged
cps image diff base staged --paths --json
cps boot rollback --dry-run
cps boot activate --dry-run "$environment"
```

`image diff` compares committed package identities, manifest digests, local
requests, and profile roles (`--paths` adds managed files and owners; use
`cps verify` to check on-disk files). `rollback --dry-run` and
`activate --dry-run` compare the currently selected environment with the target
and accept `--paths` and `--json`.

## The loader configuration

On first systemd-boot registration, CPS creates `loader/loader.conf` (direct
UEFI boot uses no `loader.conf`):

```text
default cps-IMAGE-REVISION.conf
timeout 0
editor no
auto-entries no
auto-firmware no
```

CPS edits **only** `default` (known-good) and `preferred` (pending trial),
leaving your comments, key order, and settings like `timeout` or `console-mode`
intact. Because older releases ignore `preferred`, CPS requires **systemd-boot
262 or newer** ([selection logic](https://github.com/systemd/systemd/blob/v262/src/boot/boot.c#L1717)).

<details markdown="1">
<summary>Loader version checks, refused <code>loader.conf</code> settings, and EFI variable overrides</summary>

**Refused `loader.conf` settings** (CPS stops and names the key):
- A `default` that is not a concrete `cps-….conf` ID (wildcards like `cps-*.conf` are refused).
- A `preferred` that is not a CPS entry, or a `preferred` without a `default`.
- Duplicate `default` or `preferred` lines, or single-quoted values.
- `timeout menu-force`, `4294967295`, or `4294967294` (blocks unattended fallback; use seconds, `menu-hidden`, or `menu-disabled`).

**Version check:** On a mounted ESP, CPS checks `#### LoaderInfo: systemd-boot …`
in every `EFI/*/*.efi` binary (skipping `EFI/cps`, `EFI/cps-uefi`, and
`EFI/linux`), falling back to the running loader's `LoaderInfo` EFI variable if
none exist. In offline [`image disk`](disk-image.md), it checks
`EFI/systemd/systemd-boot*.efi` and `EFI/BOOT/boot*.efi`. Run `bootctl update`
if an older loader is reported.

### Firmware variable overrides

When systemd-boot booted the host from the managed ESP (`LoaderDevicePartUUID`),
CPS reads `efivarfs` and stops (printing the `bootctl` command to clear it) if
an EFI variable overrides CPS:
- `LoaderEntryPreferred` (`bootctl set-preferred`) differs from CPS `preferred`.
- `LoaderEntryDefault` (`bootctl set-default` or menu `d`) differs from CPS `default`.
- `LoaderConfigTimeout` (`bootctl set-timeout`) holds a disallowed timeout like `menu-force`.
- `LoaderConfigTimeoutOneShot` (`bootctl set-timeout-oneshot` or `systemctl reboot --boot-loader-menu`) is not a positive number of seconds.

Empty or matching variables are fine; `LoaderEntryOneShot` and SMBIOS
`io.systemd.boot.timeout=` are left alone.
([systemd-boot EFI variables](https://www.freedesktop.org/software/systemd/man/latest/systemd-boot.html#EFI%20Variables))

</details>
