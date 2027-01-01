# Declare systemd and kernel actions

[Documentation](../README.md) · [Package maintainers](README.md)

CPS never runs package install or post-install scripts. Instead, you ship ordinary vendor files under `/usr` and declare in your manifest what systemd should do with them. CPS runs systemd's own tools on your behalf, both offline and on live systems.

If a shared file has to be rebuilt from inputs shipped by many packages (like icon caches or the udev hardware database), use a [trigger](triggers.md) instead.

## On this page

- [Offline systemd actions](#offline-systemd-actions)
- [Kernel packages](#kernel-packages)

## Offline systemd actions

Use `sysusers`, `tmpfiles`, and `preset` in your manifest whenever a package needs a system account, runtime or `/var` directories, or default service enablement:

```kdl
schema-version 1 kind="package-manifest"
package "service/example" publisher="canopa" version="1.0.0-0" {
    file "usr/lib/sysusers.d/example.conf" mode="0644"
    sysusers "example.conf"
    file "usr/lib/tmpfiles.d/example.conf" mode="0644"
    tmpfiles "example.conf"
    file "usr/lib/systemd/system/example.service" mode="0644"
    preset "example.service"
}
```

Each action references an immutable `file` action (not `preserve=#true`) in the same package and automatically inherits its architecture and facet:

| Node | Looks in | Expected filename |
| --- | --- | --- |
| `sysusers NAME` | `usr/lib/sysusers.d` | ends in `.conf` |
| `tmpfiles NAME` | `usr/lib/tmpfiles.d` | ends in `.conf` |
| `preset UNIT` | `usr/lib/systemd/system` | `.service`, `.socket`, `.timer`, `.path`, `.target`, `.mount`, `.automount`, `.swap`, or `.slice` |

> **Warning:** `preset` does not accept template or instantiated unit names containing `@` (such as `foo@.service`).

### Execution order

CPS prints every systemd action in the transaction plan and invokes the host's systemd tools against the target root in a fixed order:

1. Install package files.
2. Provision accounts (`sysusers`).
3. Create directories and files (`tmpfiles`).
4. Apply unit enablement policies (`preset`).

The tools run with a fixed environment, plus `SOURCE_DATE_EPOCH` when CPS has it, so accounts in a [reproducible image](../client/profiles.md#provisioning-the-same-composition-on-another-machine) do not carry the day it was composed.

Because accounts are created before `tmpfiles`, a rule like `d /srv/example 0750 example example -` can immediately reference an account created in the same transaction. Target-local overrides and masks keep precedence.

### `tmpfiles.d` rules and `/var`

To keep transactions safe and reversible, CPS only allows `tmpfiles.d` rules that create missing paths: `d`, `f`, `L`, and `C`. So that CPS knows exactly where each rule writes, fields are unquoted and unescaped, and paths are absolute. The only specifier a path may use is a leading directory specifier such as `%S` or `%L`, which CPS expands. `L` targets and `C` sources use no specifiers, and a `C` source is absolute. Publication rejects anything else, and CPS runs `systemd-tmpfiles` on its expanded copy of each rule. See [`systemd-tmpfiles(5)`](https://www.freedesktop.org/software/systemd/man/latest/systemd-tmpfiles.html).

Because [packages never ship `/var`](manifests.md#packages-never-ship-var-declare-it-with-tmpfilesd-and-sysusersd), how `tmpfiles` rules run depends on the target:

- **Live system**: CPS applies `/var` and `/run` rules immediately against the mounted `/var`, so newly installed services get their directories without rebooting.
- **Inactive or staged image**: `var` is an empty mount point, so CPS defers `/var` and `/run` rules (along with boot-only rules like `d!` and `/dev`/`/proc`/`/sys` paths) until boot, when `systemd-tmpfiles-setup.service` applies them to whichever `/var` is mounted.

CPS resolves image symlinks when deciding where a rule writes—for example, if `/srv` symlinks to `/var/srv`, `d /srv/www` is deferred on an inactive image, and rules resolving into CPS state are skipped.

### Unit presets

`preset` applies the image's [systemd preset](https://www.freedesktop.org/software/systemd/man/latest/systemd.preset.html) policy while respecting administrator choices:

- **Fresh install**: clears stale enablement links pointing at the new vendor unit, then applies its preset.
- **Upgrade**: leaves existing enablement state, local overrides, and masks untouched.
- **Removal**: removes persistent enablement links that pointed directly to the removed vendor unit.

> **Tip:** To rebuild a shared file from fragments across many packages (such as `etc/udev/hwdb.bin`), declare a [trigger](triggers.md#regenerate-the-hardware-database) instead of a systemd action.

## Kernel packages

Add a `kernel-install` node naming the kernel release (matching `usr/lib/modules/RELEASE`, at most one per manifest) so CPS prepares and verifies boot artifacts automatically:

```kdl
schema-version 1 kind="package-manifest"
package "system/kernel" publisher="canopa" version="7.2.11-1" {
    file "usr/lib/modules/7.2.11-arch1-1/vmlinuz" mode="0644"
    file "usr/lib/modules/7.2.11-arch1-1/initrd" mode="0644"
    kernel-install "7.2.11-arch1-1" initrd=#true
}
```

Ship the kernel image at `usr/lib/modules/RELEASE/vmlinuz`, and pick one approach for the initramfs:

- Ship a prebuilt `usr/lib/modules/RELEASE/initrd` and set `initrd=#true` on `kernel-install`, when the kernel needs its own initramfs.
- Omit `initrd=#true` and ship no `initrd` file. Then either a separate package ships a prebuilt `usr/lib/modules/RELEASE/initrd` (such as `system/kernel-initrd`), or an installed [initramfs trigger](triggers.md#generate-an-initramfs) generates it during the transaction.

A separate initramfs package and a generator trigger claim the same path, so they cannot be installed together. Have the initramfs package `exclude` the generator's package, and installing either one replaces the other; CPS re-prepares and stages the kernel whenever the initramfs changes source or content. Without either, the kernel boots without an initramfs.

> **Warning:** A packaged `usr/lib/modules/RELEASE/initrd`, from the kernel's package or another, conflicts with any installed trigger whose `output` covers it. Also, a transaction cannot remove the image's selected kernel without replacing it.

When a transaction installs or replaces the selected kernel, CPS runs the host's `kernel-install add` (using systemd's Type #1 BLS plugin) into a private boot tree inside the image and verifies the prepared kernel and initrd against the signed manifest of the package that ships them or the recorded trigger digest. On staged upgrades, `boot activate` publishes those verified boot files automatically—omit `--kernel` and `--initrd` for manifest-managed kernels (see [boot setups](../setups/README.md)).
