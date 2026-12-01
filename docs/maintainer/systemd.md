# Declare systemd and kernel actions

[Documentation](../README.md) · [Package maintainers](README.md)

CPS never runs package install or post-install scripts. Arbitrary scripts are hard to audit, break offline image builds, and leave untracked state behind. Instead, you ship ordinary vendor files under `/usr` and declare in your manifest what systemd should do with them. CPS runs systemd's own tools on your behalf, both offline and on live systems.

If a shared file has to be rebuilt from inputs shipped by many different packages (like icon caches or the udev hardware database), use a [trigger](triggers.md) instead.

## On this page

- [Offline systemd actions](#offline-systemd-actions)
- [Kernel packages](#kernel-packages)

## Offline systemd actions

Use `sysusers`, `tmpfiles`, and `preset` in your manifest whenever a package needs a system account, runtime or `/var` directories, or default service enablement.

### Step 1: Ship the vendor files and declare their actions

Here is a complete manifest for a daemon that needs a service account, two `/var` directories, and a systemd unit:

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

Each action points to a vendor file shipped by the same package:

| Node | Names a file in | File name |
| --- | --- | --- |
| `sysusers NAME` | `usr/lib/sysusers.d` | ends in `.conf` |
| `tmpfiles NAME` | `usr/lib/tmpfiles.d` | ends in `.conf` |
| `preset UNIT` | `usr/lib/systemd/system` | a `.service`, `.socket`, `.timer`, `.path`, `.target`, `.mount`, `.automount`, `.swap`, or `.slice` unit |

Ship the referenced file as an immutable `file` action (not `preserve=#true`). The systemd action automatically inherits that file's architecture, facet, and variant selection.

> **Warning:** `preset` does not accept template or instantiated unit names containing `@` (such as `foo@.service`).

<details markdown="1">
<summary>Naming validation rules</summary>

- `sysusers`, `tmpfiles`, and `preset` names must start with an ASCII letter or digit and contain only ASCII letters, digits, `.`, `_`, and `-`, up to 255 bytes.

</details>

### Step 2: Understand execution order

CPS prints every systemd action in the transaction plan and invokes the host's systemd tools with the target image as their alternate root. Every transaction runs in a fixed order:

1. Install package files.
2. Provision accounts (`sysusers`).
3. Create directories and files (`tmpfiles`).
4. Apply unit enablement policies (`preset`).

Because accounts are created before `tmpfiles` runs, a rule like `d /srv/example 0750 example example -` can immediately use an account declared in the same transaction. New or changed `sysusers` and `tmpfiles` declarations are processed by name, while target-local overrides and masks keep precedence.

### Writing valid `tmpfiles.d` rules

To keep transactions safe and reversible, CPS only allows `tmpfiles.d` rules that create missing paths: `d`, `f`, `L`, and `C`. Publication rejects any other rule type.

Boot-only rules (like `d!`) and paths under `/dev`, `/proc`, and `/sys` are deferred until boot. On an inactive image, `/run` and `/var` are deferred to boot as well; on a live system, they run right away. See [systemd-tmpfiles](https://www.freedesktop.org/software/systemd/man/latest/systemd-tmpfiles.html) for the full rule syntax.

<details markdown="1">
<summary>Path syntax rules for tmpfiles.d</summary>

- Every rule path must be unquoted, must not contain `.` or `..`, and must start with `/` or a supported leading directory specifier (`%S`, `%C`, `%L`, `%t`, `%T`, `%V`, or `%h`).

</details>

### How `/var` rules behave live vs. offline

Packages never ship files directly under `/var`; they declare what they need there with `sysusers.d` and `tmpfiles.d` (see [Packages never ship /var](manifests.md#packages-never-ship-var-declare-it-with-tmpfilesd-and-sysusersd)). What happens when you install the package depends on the target:

- On a running system, CPS runs the `tmpfiles` rules against the mounted `/var`, so a newly installed service gets its directories right away without rebooting.
- In an inactive image (a staged boot environment or an offline root), `var` is just an empty mount point because the real `/var` lives outside the image. CPS defers `/var` rules to boot, when `systemd-tmpfiles-setup.service` applies them to whichever `/var` gets mounted. By then, accounts like `example` are already in the image's `/etc/passwd` from the `sysusers` step.

<details markdown="1">
<summary>How CPS resolves symlinks and specifiers in tmpfiles.d paths</summary>

CPS decides where a rule writes by resolving symlinks inside the image, not by looking at the raw path string (matching how `systemd-tmpfiles` follows image symlinks):

- If `/srv` symlinks to `/var/srv`, `d /srv/www` resolves into `/var` and is deferred on an inactive image.
- If `/lib` symlinks to `usr/lib`, `d /lib/sysimage/cps/x` resolves into CPS state and is skipped.
- Resolution takes into account symlinks created by `L` rules in the same run, and skips rules leading into `/var` of an inactive image, into CPS state, or into kernel filesystems.
- Machine-specific specifiers such as `%m` stop resolution because they depend on the booted machine.
- A rule targeting a path inside a tree copied by a `C` rule in the same run fails the transaction, because the copied tree determines where that path resolves.

</details>

### How unit presets work

`preset` applies the image's enablement policy to newly installed units while respecting administrator choices. On fresh installs, CPS clears any stale enablement links pointing at the new vendor unit before applying its preset. On upgrades, existing enablement state, local overrides, and masks stay untouched. When a vendor unit is removed, CPS cleans up persistent enablement links that pointed directly to it.

See [systemd presets](https://www.freedesktop.org/software/systemd/man/latest/systemd.preset.html) for preset file syntax.

> **Tip:** Need to rebuild a shared file from inputs across many packages, such as `etc/udev/hwdb.bin`? Use a [trigger](triggers.md) instead of a systemd action. For example, the systemd package declares the [`hwdb` trigger](triggers.md#regenerate-the-hardware-database), which runs `systemd-hwdb --strict update` once per transaction whenever `usr/lib/udev/hwdb.d` changes.

### Testing systemd actions

Build CPS with `cargo build` and run [`tests/systemd-actions.sh`](../../tests/systemd-actions.sh) to exercise the real systemd helpers against a staged root, including recovery when a `tmpfiles` step fails after `sysusers` has already run.

## Kernel packages

An image can select one kernel straight from its package manifests. Add a `kernel-install` node naming the kernel release (matching `usr/lib/modules/RELEASE`) so CPS prepares and verifies the boot artifacts automatically:

```kdl
schema-version 1 kind="package-manifest"
package "system/kernel" publisher="canopa" version="7.2.11-1" {
    file "usr/lib/modules/7.2.11-arch1-1/vmlinuz" mode="0644"
    file "usr/lib/modules/7.2.11-arch1-1/initrd" mode="0644"
    kernel-install "7.2.11-arch1-1" initrd=#true
}
```

### Kernel manifest rules

Ship the kernel image at `usr/lib/modules/RELEASE/vmlinuz`. For the initramfs, pick one of two approaches:

- Ship a prebuilt `usr/lib/modules/RELEASE/initrd` and set `initrd=#true` on `kernel-install`.
- Omit `initrd=#true` (and do not ship an `initrd` file) so an installed [initramfs trigger](triggers.md#generate-an-initramfs) generates `usr/lib/modules/RELEASE/initrd` during the transaction.

> **Warning:** Declaring `initrd=#true` conflicts with any installed trigger whose `output` covers `usr/lib/modules/RELEASE/initrd`. Also, a transaction cannot remove the image's selected kernel without replacing it.

<details markdown="1">
<summary>Kernel manifest validation limits</summary>

- Each manifest can have at most one `kernel-install` node.
- The release string must start with a letter or digit and contain only letters, digits, `.`, `_`, `+`, and `-`, up to 128 bytes.

</details>

### How CPS prepares and activates the kernel

When a transaction installs or replaces the selected kernel, CPS runs the host's `kernel-install add` (with systemd's Type #1 BLS plugin) into a private boot tree inside the image. It then verifies the prepared kernel and initrd against the signed manifest, or against the digest recorded when the initramfs trigger ran.

During a staged upgrade, these boot files are prepared before the new root is published. Later, `boot activate` copies them out of that root and publishes them with its boot entry. Leave out `--kernel` and `--initrd` for manifest-managed kernels; images that manage boot files manually can still pass explicit paths during [activation](../setups/README.md). See [systemd kernel-install](https://www.freedesktop.org/software/systemd/man/260/kernel-install.html) for background on the interface.
