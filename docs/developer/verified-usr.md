# A verified read-only /usr

[Documentation](../README.md) · [Developers](README.md)

An investigation for
[issue #163](https://github.com/kevinard/cps/issues/163): whether the kernel
could check every file in a boot environment's `/usr` as it is read, against
one digest that the boot chain authenticates. It can, without an object store
and without giving up Btrfs snapshot sharing. CPS implements it as
[`verified-usr`](../setups/btrfs.md#verified-usr). Canopa does not ship what its
initramfs needs yet: see [Implementation steps](#implementation-steps).

Two choices are settled: a verified `/usr` is opt-in because it
[only takes staged updates](#live-updates), and [the host signs](#who-signs) the
digest with its existing Secure Boot key.

## On this page

- [The problem](#the-problem)
- [Proposed design](#proposed-design)
- [What the prototype showed](#what-the-prototype-showed)
- [Who signs](#who-signs)
- [Live updates](#live-updates)
- [Measurement](#measurement)
- [Storage and speed](#storage-and-speed)
- [What it does not protect](#what-it-does-not-protect)
- [Alternatives](#alternatives)
- [Implementation steps](#implementation-steps)
- [Open work](#open-work)

## The problem

CPS checks a file when it installs it and when `cps verify` runs. Between the
two, root can change `/usr` unnoticed, and so can anyone who edits the disk
offline. Secure Boot and [measured boot](boot-measurements.md) authenticate the
kernel, the initramfs and the choice of root, but not the files in that root.

## Proposed design

Two kernel features do the checking:

- **fs-verity** seals a file: it becomes read-only for good, and the kernel
  checks each block it reads against the file's digest. A sealed file can still
  be renamed, linked and deleted.
- **An EROFS metadata image** describes `/usr`: names, modes, owners, extended
  attributes, and for each file the path of its contents and their digest. It
  is the format that composefs uses.

overlayfs joins them with `verity=require`: the tree comes from the metadata
image, and the contents from wherever it points. composefs normally points at a
store of objects named by digest. Here each file points at **its own path in the
boot environment's subvolume**, so `/usr/bin/bash` in the image names
`/usr/bin/bash` in the subvolume and the digest it must have.

```text
UKI command line ── digest ──> /.cps/usr.erofs ── path + digest ──> /usr/… in the subvolume
(signed, in PCR 11)            (sealed)                             (sealed files)
```

Staging an environment gains two steps. CPS seals each file it installs, and
once the triggers have run, writes `/.cps/usr.erofs` and puts its digest on the
UKI's command line. At boot, the initramfs mounts the root subvolume, checks the
image's digest, and mounts the result over the subvolume's own `/usr`.

The files stay where CPS already puts them, so package installs, snapshots,
pruning and rollback don't change. There is no store to fill or collect garbage
from. The image state is in `/.cps`, outside the sealed tree.

## What the prototype showed

A QEMU guest (Linux 7.3.11, Btrfs) used the `/usr` of a real
`system/canopa-base` image: 25,569 file paths, 569 MB. The metadata image came
from `mkfs.erofs --tar=headerball`.

| Action | Result |
| --- | --- |
| Boot systemd on the verified `/usr` | Reaches `multi-user.target`; `/etc` and `/var` are writable |
| Mount with another digest | Refused |
| Create a file in `/usr` | `EROFS` |
| Write a sealed file in the subvolume | `EPERM` |
| Replace a file in the subvolume, sealed or not | `EIO` when it is opened |
| Delete a file in the subvolume | `EIO` when it is opened |
| Change a file's mode and owner in the subvolume | No effect: `/usr` shows those in the image |
| Add a file to the subvolume | Not visible in `/usr` |
| Snapshot the environment | The seals come along |
| Update one file in the snapshot and write a new image | Mounts with the new digest |
| Clone the root mount without the mounts on it (`open_tree`) | Shows the subvolume's own `/usr`, which is how CPS could read a running environment |

A second test used the index that CPS writes for the same `/usr`, and an
initramfs with systemd and the unmodified `mount.composefs` 1.0.8. The system
booted, all 25,569 files read back, and a file replaced or deleted in the
subvolume returned `EIO`. With a wrong digest the boot stopped in the
initramfs's emergency mode. No CPS code runs in the initramfs: the command line
carries

```text
rd.systemd.mount-extra=/sysroot/.cps/usr.erofs:/sysroot/usr:composefs:ro,basedir=/sysroot,digest=…
```

`mount.usr=` does not work here. systemd 263 generated no mount unit for it when
the source was a file.

Two independent composes of one image lock gave a byte-identical metadata image
once the CPS state was out of `/usr`, so the digest can be predicted from a lock.

## Who signs

**The host, with the key it already has.** The digest is part of the UKI's
command line, which `sbctl` signs with the host's `db` key. It adds no key, and
it works for any mix of packages, facets and local packages. It needs `uki=#true`
or `uefi=#true` with Secure Boot; a plain `systemd-boot` entry authenticates
nothing.

**A publisher can vouch for the digest as well.** Because it is reproducible, a
publisher could sign the digest that a release profile produces. A host that
matches the profile exactly, or a verifier, can compare the two. That tells a
verifier that the host runs the release, but it cannot replace the host's
signature: facets, local packages and the subvolume differ per host.

## Live updates

**A verified environment only takes staged updates.** overlayfs leaves changes
beneath a mounted overlay undefined. In the prototype, a file updated in place
returned `EIO` until a new image was mounted.

Mounting a new image over `/usr` did work with a process still running on the old
one. But CPS would have to hide the gap between the first file it replaces and
the new mount, and a digest that is mounted live is on no signed command line.
So everyday commands such as `cps install` would stage a trial and need a
reboot, as kernel updates do today. That is the main cost for a desktop, and why
this is opt-in.

Changes that leave `/usr` alone, such as editing `/etc` or freezing a package,
stay live. A change that runs a trigger is staged wherever the trigger writes,
because triggers run on the whole root.

## Measurement

Nothing new is needed. `systemd-stub` measures the command line into PCR 11, so
the host's [signed PCR 11 policy](boot-measurements.md#what-cps-implements)
covers the digest, and a UKI with another digest does not unseal the disk.
`cps boot measurements --json` already reports the command line. A verifier
checks the quote against it, then compares the digest with the one it expects
for the host's image lock.

## Storage and speed

For the 569 MB `/usr` above:

| Cost | Measured |
| --- | --- |
| Seals | 73 MiB of Btrfs metadata, stored twice under the default `DUP` profile |
| Metadata image | 6.5 MB per environment |
| A staged update of one small file | 7.1 MB, nearly all of it the new image |
| Sealing every file | 1.2 to 1.4 s with 4 threads; an update seals only new files |
| Hashing files and writing the image | About 3 s with an unoptimized script |
| Mounting | Under 1 ms |
| Reading all of `/usr`, not cached | 1.9 to 2.6 s, against 0.5 to 0.6 s unsealed |
| Reading all of `/usr`, cached | 0.12 s, against 0.08 s |

Snapshots share the seals as they share the files. The seals take far more than
the hashes alone, which would be about 5 MB: most files here are small, and each
pays for at least a descriptor or a whole block of hashes. The uncached reads
ran while other VMs used the host, so treat them as rough.

## What it does not protect

- **A root attacker who can use the host's keys.** They can build and sign
  another environment. Keeping the `db` key off the host prevents that, but then
  something else has to sign every update.
- **`/etc` and `/var`.** Both stay writable, so a unit in `/etc/systemd/system`
  still persists across reboots.
- **The running system.** Root can mount something else over `/usr` until the
  next boot.
- **Package files outside `/usr`,** such as `/opt`.
- **Older environments.** Every UKI that still verifies can still boot.

## Alternatives

| | This design | composefs object store | One sealed image per environment |
| --- | --- | --- | --- |
| Contents | The environment's own files | Objects named by digest | Inside the image |
| Shared between environments | By Btrfs snapshots | By digest | No: 569 MB each |
| Cleanup | Deleting the subvolume | Garbage collection across environments | Deleting the image |
| Changes to how CPS installs files | Seal each file | Write to the store, and keep no files in the subvolume | Build the whole image |
| Needs Btrfs | Yes | No | No |

zones keeps an object store because its zones share releases across datasets.
CPS boot environments already share files through snapshots. The zones code that
seals files, checks a digest and mounts the overlay (`canopa-image`) does what
CPS needs, apart from where the contents are.

## Implementation steps

1. **Done.** `verified-usr=#true` in `boot-btrfs`, allowed only with a signed
   UKI, seals the files of staged environments, writes the index, and adds its
   digest to the command line. Staging fails while `/usr` holds a file that no
   package or trigger accounts for. A transaction removes the index before it
   changes anything, so an environment never keeps a stale one.
2. **Done.** CPS works on a running verified environment. It reads the files
   beneath the mount through a clone of the root mount, and stages any change to
   `/usr`. It recognizes such a system by the index's digest on the kernel
   command line, and still refuses a root whose `/usr` is any other mount.
3. **Done.** A [VM test](boot-tests.md#verified-usr) with Secure Boot: boot,
   tamper, staged update, fallback.
4. **Done.** `mount.composefs` and the `erofs` and `overlay` modules are in
   Canopa's initramfs, and `erofs-utils` and composefs have recipes.

## Open work

- **Images made offline.** `cps image disk` fills the file system with
  `mkfs.btrfs --rootdir`, which cannot seal files. The first environment of such
  a disk would be unverified until the first staged update, or need sealing on
  first boot. An installer that mounts the target can seal it directly.
- **Installed systems.** Canopa's installer registers the root without a UKI,
  and CPS cannot change the boot type of a registered environment. The installer
  has to set up signed UKIs
  ([canopa-install#2](https://github.com/kevinard/canopa-install/issues/2)).
- **`/usr/local`.** It becomes read-only like the rest. Local files there would
  need a symlink into `/var`.
- **Python bytecode.** Python run as root on an environment that is not verified
  yet writes `__pycache__` for modules packaged without it, and staging then
  refuses those files. CPS runs `ukify` with bytecode writing off.
- **Not tested.** A TPM, a desktop, and real hardware. An encrypted Canopa server
  passed in a VM with Secure Boot: staged changes, tampering, and a rollback.
