# Boot measurements across upgrades

[Documentation](../README.md) · [Developers](README.md)

An investigation for
[issue #123](https://github.com/kevinard/cps/issues/123): how a TPM or a
remote verifier could tell that a host booted an approved release with an
authorized root, and which of two designs fits CPS. CPS implements the first
step of the [recommendation](#recommendation): signed PCR 11 policies from a
host key, and a host record for verifiers.

## On this page

- [What CPS builds today](#what-cps-builds-today)
- [What firmware and systemd measure](#what-firmware-and-systemd-measure)
- [Publisher-built UKIs with signed PCR 11 predictions](#publisher-built-ukis-with-signed-pcr-11-predictions)
- [Per-host measurement policies](#per-host-measurement-policies)
- [Comparison](#comparison)
- [Recommendation](#recommendation)
- [What CPS implements](#what-cps-implements)
- [Recovery when measurements change](#recovery-when-measurements-change)
- [Open work](#open-work)

## What CPS builds today

With `uki=#true` or `uefi=#true`, CPS builds one UKI per boot environment on
the host ([`src/boot/uki.rs`](../../src/boot/uki.rs)). `ukify` combines:

- the kernel from the image's kernel package, checked against its manifest
  digest;
- the initramfs, either shipped prebuilt by a package or generated on the
  host by an [initramfs trigger](../maintainer/triggers.md#generate-an-initramfs)
  from the image and its `/etc`;
- a command line from `command_line` in
  [`src/boot/systemd_boot.rs`](../../src/boot/systemd_boot.rs):
  `root=UUID=…` or `root=PARTUUID=…`, `rootflags=subvolid=N` for the
  environment's Btrfs subvolume, the `options` from `boot-btrfs`,
  `lockdown=integrity`, and the digest of `/usr` if it is
  [verified](verified-usr.md).

`sbctl` signs the UKI with the host's own `db` key. The ESP entry records the
UKI digest and command line (`# cps-uki-sha256`, `# cps-uki-cmdline`), and
`cps boot activate` and `bless` check both before selecting an environment.
With a host PCR key configured, `ukify` also embeds the public key
(`.pcrpkey`) and a signed PCR 11 policy (`.pcrsig`); see
[What CPS implements](#what-cps-implements). CPS does not enroll TPM tokens.
The subvolume ID differs for every environment, so every staged trial has a
different command line and a different UKI.

## What firmware and systemd measure

| PCR | Measured by | Content | Across CPS upgrades |
| --- | --- | --- | --- |
| 1 | Firmware | `BootOrder` and `Boot####` entries | Changes under direct UEFI, where each environment adds an entry and blessing rewrites `BootOrder` |
| 4 | Firmware | Hash of each EFI binary started | Changes with every UKI |
| 7 | Firmware | Secure Boot state and the `db` certificate that verified each binary | Stable while the signing certificate stays the same |
| 9 | Kernel | The initramfs | Changes when the initramfs changes |
| 11 | `systemd-stub`, `systemd-pcrphase` | UKI sections (`.linux`, `.initrd`, `.cmdline`, `.osrel`, `.uname`, `.sbat`, `.pcrpkey`), then boot phase strings | Changes with every UKI; predictable from its sections |
| 12 | `systemd-stub` | Command line from addons or the boot loader, credentials | Unused by CPS UKIs, whose `.cmdline` is embedded |
| 15 | `systemd-pcrfs`, `systemd-cryptsetup` | Root file system identity, volume keys | Does not record the Btrfs subvolume |

Under Secure Boot, `systemd-stub` ignores a command line passed by the boot
loader when the UKI embeds one, so the root selector in `.cmdline` is covered
by both the `db` signature and PCR 11. It is the only place a measured boot
records which subvolume was selected: neither PCR 15 nor firmware records it.

## Publisher-built UKIs with signed PCR 11 predictions

The publisher builds the UKI once per release, signs it with a `db` key
enrolled on every host, and embeds a `.pcrsig` signed with a publisher PCR
key (`ukify --pcr-private-key`). Hosts enroll LUKS2 with
`systemd-cryptenroll --tpm2-public-key=publisher.pem --tpm2-public-key-pcrs=11`,
usually with PCR 7 bound literally. The verifier maps PCR 11 to a UKI
digest, the UKI digest to a package in the signed catalog, and the catalog
to the approved release.

- **Kernel and initramfs:** authenticated against the release, since both are
  publisher inputs. The initramfs must be generic (a prebuilt package such as
  `system/kernel-initrd`), so `/etc` edits such as `crypttab` or dracut
  drop-ins never reach it.
- **Kernel options:** only options shared by every host. `rd.luks.name=`,
  `root=`, and per-host `options` cannot be embedded.
- **Root:** must come from `systemd-gpt-auto-generator`, which requires the
  root on the boot disk with a Discoverable Partitions type. Multi-device
  Btrfs and roots on another disk are out. The partition choice is not
  measured.
- **Subvolume:** has no authenticated source. A host-signed addon with
  `rootflags=subvolid=N` is measured into PCR 12, but needs a host `db` key
  and a host-signed PCR 12 policy, which is the per-host design again. The
  Btrfs default subvolume is unmeasured and global, so a failed trial's
  fallback would mount the trial again. An initramfs that maps the selected
  boot entry to a subvolume reads unmeasured EFI variables, so any signed
  environment, including an older vulnerable one, can be chosen.
- **Secure Boot:** hosts trust the publisher certificate in `db` (or shim
  and MOK) and hold no signing key.

A publisher PCR 11 signature therefore proves the kernel and initramfs, but
not the root or subvolume the host booted. Rejecting an unauthorized root
selection needs a per-host component in every variant.

## Per-host measurement policies

CPS keeps building host-specific UKIs and makes their measurements
verifiable. Two TPM policies fit:

- **Signed PCR 11 policy with a host key.** CPS passes a host PCR key to
  `ukify --pcr-private-key` when it builds each UKI. LUKS2 is enrolled once
  with `--tpm2-public-key=host.pem --tpm2-public-key-pcrs=11 --tpm2-pcrs=7+12`,
  PCR 12 bound to zero.
  Every new environment unlocks without re-enrollment, and a UKI with
  another root or subvolume gets no signature without the host key. Old
  signatures cannot be revoked, so every UKI that still verifies under
  Secure Boot also still unlocks.
- **`systemd-pcrlock`.** CPS runs `systemd-pcrlock lock-uki` for each UKI it
  installs, removes the lock when it prunes or discards an environment, and
  rebuilds the policy in a TPM NV index. LUKS2 is enrolled with
  `--tpm2-pcrlock`. This matches the CPS lifecycle (stage adds, prune
  removes) and revokes pruned environments, but `systemd-pcrlock` is still
  marked experimental.

How each input is authenticated:

| Input | How it is authenticated |
| --- | --- |
| Root and subvolume | Embedded `.cmdline`: covered by the host `db` signature and PCR 11 |
| Kernel options | Same as the root |
| Kernel | PCR 11 `.linux`; its digest matches the kernel package manifest in the signed catalog |
| Initramfs | PCR 11 `.initrd`; a prebuilt initramfs matches its package, a generated one matches only the host's own trigger output |
| Secure Boot policy | PCR 7 bound literally: the host `db` certificate and Secure Boot state |

A remote verifier cannot derive these values from the release alone. For
each environment it needs a record from the host: environment ID, subvolume
ID, command line, kernel digest, initramfs digest, UKI digest, image
revision, and catalog pins. CPS already holds all of these in the ESP entry
and image state. The verifier recomputes PCR 11 from the record
(`systemd-measure calculate`), compares it with the TPM quote, checks the
kernel digest against the approved catalog, and checks the root selector
and subvolume against the host's registered layout.

Trial boot, blessing, and fallback change nothing here: blessing renames the
systemd-boot entry or rewrites `BootOrder` without touching the UKI, and a
failed trial falls back to an older UKI that carries its own signature or
lock. Two hosts with different layouts, such as a GPT `PARTUUID` root and a
LUKS2 root unlocked through `rd.luks.name=`, differ only in their command
lines and records. Avoid binding PCR 1 or PCR 4, which change on every
direct UEFI trial and every UKI.

## Comparison

| | Publisher-built UKI | Per-host policy |
| --- | --- | --- |
| Kernel tied to release | Directly through PCR 11 | Through the host record and the kernel package digest |
| Initramfs | Must be generic | Prebuilt or host-generated |
| Root and subvolume | Not authenticated without a host-signed addon | Authenticated by the `db` signature and PCR 11 |
| Storage layouts | Single disk with Discoverable Partitions | Any layout CPS supports |
| Trial fallback | Needs an unmeasured subvolume choice | Unchanged |
| Keys on the host | None, unless addons are used | `db` key and a PCR key, or `pcrlock` NV policy |
| Revoking old environments | Not with signed PCR policies | With `systemd-pcrlock` |
| Verifier input | Catalog only | Catalog plus a per-environment host record |

## Recommendation

Keep host-built UKIs and add per-host measurement policies. Publisher-built
UKIs leave the root and subvolume unauthenticated, which is exactly the
selection this investigation needs to protect, and they would drop
multi-device and encrypted multi-disk layouts. Start with a signed PCR 11
policy from a host PCR key, stored with the `sbctl` keys on a persistent
mount, and bind PCR 7 literally. Add `systemd-pcrlock` once it is stable to
revoke pruned environments. Shipping a prebuilt initramfs strengthens the
link from the initramfs to the release where hosts can use one.

## What CPS implements

`pcr-private-key` and `pcr-public-key` in `boot-btrfs` (or
`--pcr-private-key` and `--pcr-public-key` on `cps boot activate`) name a PEM
key pair. CPS passes the private key to `ukify --pcr-private-key` for every
UKI it builds, trial, backup, or bootstrap, signing PCR 11 for the phases
`enter-initrd`, `enter-initrd:leave-initrd`, `…:sysinit`, and `…:ready`.
ukify derives `.pcrpkey` from the private key, and CPS disables the automatic
`.hwids` section, whose PCR 11 measurement it does not predict. CPS refuses a
private key not owned by root or readable by group or others, or stored on
the subvolume of the activated root or of a registered running root, and a
public key file holding anything but one PEM public key. A UKI built for a
new entry must carry a `.pcrsig` and a `.pcrpkey` equal to the configured
public key, so a mismatched key pair fails activation.

Signing through `ready` lets the booted system unseal as well as the
initramfs. PCR 11 does not cover systemd-stub's companion files: addons,
credentials, and configuration extensions on the ESP are measured into PCR 12,
and a `db`-signed command-line addon could select another subvolume. CPS UKIs
load none, so enrollment binds PCR 12 to zero.
Blessing and fallback select existing UKIs, which keep their signatures. See
[Measured boot and TPM-bound unlock](../setups/btrfs.md#measured-boot-and-tpm-bound-unlock).

`cps boot measurements --json` is the host record. For each UKI environment
it reports the ID, name, revision, trial status, command line, subvolume ID,
UKI, kernel, and initramfs digests, the embedded PCR public key, whether the
UKI is signed, and the PCR 11 value of each phase, which CPS computes from
the UKI on the ESP as `systemd-measure calculate` does (see
[JSON output](../reference/json.md#boot-measurements)). The image revision
and catalog pins come from `cps status --json` in each environment.

A [staged kernel handover](../client/system.md#switch-to-a-staged-kernel-with-handover)
is unmeasured: `kexec` keeps the running boot's PCRs, so the new initramfs
sees the old PCR 11 plus repeated phase measurements and cannot unseal. With
a PCR key configured, `cps boot handover` refuses and `unattended-upgrade`
rejects `reboot "handover"`; a trial whose UKI carries a PCR 11 policy is
refused for handover however it was activated. The record's `running_handover` flags a kernel that came
from a handover.

[`tests/boot-measurements-vm.sh`](../../tests/boot-measurements-vm.sh)
demonstrates the design under OVMF Secure Boot and `swtpm` on two layouts
(see [the VM suite](boot-tests.md#measured-boot-and-tpm-bound-unlock)).

## Recovery when measurements change

When the TPM refuses to unseal, `systemd-cryptsetup` falls back to another
LUKS2 keyslot, so every host needs a recovery key enrolled beforehand
(`systemd-cryptenroll --recovery-key`). After unlocking:

1. Read the current values with `systemd-analyze pcrs`, and the event logs
   in `/sys/kernel/security/tpm0/binary_bios_measurements` and
   `/run/log/systemd/tpm2-measure.log`.
2. If an expected change caused it, such as a firmware update, a `db` or
   `dbx` update, or a new signing certificate, re-enroll:
   `systemd-cryptenroll --wipe-slot=tpm2 --tpm2-device=auto` with the same
   policy options.
3. Otherwise treat it as tampering. Do not re-enroll. Roll back with
   `cps boot rollback`, which checks the ESP digests of the fallback before
   selecting it, and compare the UKI on the ESP with its recorded
   `# cps-uki-sha256`.

## Open work

- **Revocation.** Every UKI signed with the host PCR key unlocks for as long
  as it verifies under Secure Boot, including pruned environments. Revoking
  them needs `systemd-pcrlock`, once it is no longer experimental, or a
  rotated PCR key and re-enrollment.
- **Enrollment.** CPS signs policies but does not enroll TPM tokens; the
  administrator runs `systemd-cryptenroll` once per volume.
- **Verifier.** The host record covers the boot artifacts. A verifier also
  joins `cps status --json` from each environment for the image revision and
  catalog pins, and checks quotes against the record; neither lives in CPS.
- **VM coverage.** The scenario boots UKIs through systemd-boot only; direct
  UEFI (`uefi=#true`) is covered by unit tests, not by a measured boot. Its
  BusyBox PID 1 stands in for the systemd units that extend the `sysinit`
  and `ready` phases and bless a trial, and it does not run in CI.
