# Regenerate shared caches with triggers

[Documentation](../README.md) · [Package maintainers](README.md) ·
[systemd and kernel actions](systemd.md)

Many Linux subsystems compile one shared file from inputs dropped in by dozens of packages: GSettings schemas, icon and MIME caches, the udev hardware database, kernel module dependency lists, or an initramfs. Because CPS has no install scripts, a **trigger** is the single mechanism for rebuilding those derived files.

The package that ships the cache-building tool declares the trigger; packages that only drop in data files (like a `.desktop` file or a `.hwdb` fragment) need no trigger declaration at all. CPS runs each trigger at most once per transaction, after all files are written, inside a sandbox confined strictly to its declared outputs.

## On this page

- [Declare a trigger](#declare-a-trigger)
- [When triggers run](#when-triggers-run)
- [Generated paths](#generated-paths)
- [Write a handler](#write-a-handler)
- [Run handlers without namespaces](#run-handlers-without-namespaces)
- [Reruns, resume, and abort](#reruns-resume-and-abort)
- [Common triggers](#common-triggers)
- [Reload services](#reload-services)
- [Regenerate the hardware database](#regenerate-the-hardware-database)
- [Generate an initramfs](#generate-an-initramfs)

## Declare a trigger

Add a `trigger` block inside the `package` node of the package shipping the handler executable. Here is how GLib recompiles GSettings schemas whenever any package changes a schema file:

```kdl
schema-version 1 kind="package-manifest"
package "desktop/glib" publisher="canopa" version="2.86.0-0" {
    dir "usr/share/glib-2.0/schemas" mode="0755"
    file "usr/bin/glib-compile-schemas" mode="0755"
    trigger "schemas" {
        run "usr/bin/glib-compile-schemas" "usr/share/glib-2.0/schemas"
        watch "usr/share/glib-2.0/schemas/*.xml"
        watch "usr/share/glib-2.0/schemas/*.override"
        output "usr/share/glib-2.0/schemas/gschemas.compiled"
    }
}
```

| Node | Meaning |
| --- | --- |
| `trigger NAME` | Unique trigger name within the package. Optional `timeout=SECONDS` overrides the 300-second default. |
| `run HANDLER ARG...` | Immutable executable shipped by the same package, plus fixed string arguments. Paths are image-relative and the handler starts in `/`. |
| `watch PATTERN` | One or more [patterns](builds.md#patterns) whose changes fire the trigger. |
| `output PATTERN` | Paths the handler generates (matching a directory covers everything inside it). |
| `reload UNIT`, `restart UNIT` | Services to reload or restart after a live run, if active. |

A trigger follows the facet and architecture of its handler file, cannot carry its own selectors, and never adds package dependencies. Omit `run` and `output` for a trigger that only [reloads or restarts services](#reload-services).

## When triggers run

After writing all package files in a transaction, CPS runs a trigger once if a package added, changed, or removed a watched path (including via facet changes), if the trigger's own package was installed or upgraded, or if another trigger in the same transaction generated a watched path. Local edits under `/etc` do not fire triggers; after one, rerun the trigger that reads it with [`cps trigger run`](#reruns-resume-and-abort).

Every transaction runs in a fixed order:

1. Package files are written.
2. `sysusers`, `tmpfiles`, and `preset` actions run so handlers can rely on new accounts.
3. Triggers run. A trigger watching another trigger's outputs runs after it (watch cycles fail the plan).
4. `kernel-install` runs so a trigger-generated initramfs is ready for boot preparation.

The plan displays each scheduled trigger as `Run trigger PACKAGE:NAME`.

## Generated paths

Declaring an `output` gives the trigger's package exclusive ownership of every matching path. Publication and planning reject outputs that overlap shipped files or another trigger's outputs, and CPS never follows symlinks into an output directory (declare outputs at the merged target, such as `usr/lib`, not `lib`). Because handlers cannot create directories outside their outputs, always ship the nearest parent directory in the trigger's package (for example, `dir "etc/udev"` for the hardware database).

When a trigger is removed, its handler is deselected, or an upgrade changes its outputs, CPS removes the obsolete generated paths automatically. An output can take over a directory that a package used to ship, and a package can take one back. `cps verify` accepts generated files as owned paths without verifying their contents.

> **Warning:** Neither `output` nor `watch` can name any path under `var`. `/var` is shared across boot environments and does not belong to any image. Put trigger-rebuilt caches under `/usr` or `/etc`, or rebuild `/var` caches at runtime with a systemd service or timer.

> **Note:** An output covering a boot-sensitive path such as `usr/lib/modules` makes the trigger a **boot trigger**. Any transaction that runs or removes a boot trigger requires a staged boot environment.

## Write a handler

CPS runs every handler inside [Bubblewrap](https://github.com/containers/bubblewrap) (`/usr/bin/bwrap` on the host) with the target image mounted read-only as `/`, so the handler runs the image's own binaries. Each directory holding a declared output is mounted as an overlay; when the handler exits, CPS commits only changes matching its `output` patterns and fails the trigger (leaving the image untouched) if anything else was modified.

> **Tip:** Make handlers idempotent: rebuild every declared output from the image's current files and remove outputs whose inputs are gone, since CPS may rerun a handler on already-processed files or after clearing prior outputs.

> **Warning:** Always write output files in full. Metadata-only edits (like `chmod`) or renames over an existing lower file fail the overlay commit.

Inside the sandbox, handlers have no network, a seccomp filter blocking socket creation (so they cannot talk to host daemons even as root), private empty `/tmp`, `/run`, and `/var` mounts, hidden `/sys`, `/boot`, `/home`, and CPS state, and a minimal environment (`PATH=/usr/sbin:/usr/bin`, `LC_ALL=C`, `TZ=UTC`, `CPS_TRIGGER=PACKAGE:NAME`). Generated files cannot be special files and have modes masked to `0777` (no setid bits or file capabilities).

## Run handlers without namespaces

A caller that is itself confined, such as a service in a container under Landlock, cannot start Bubblewrap. For an inactive image, `cps apply`, `cps resume`, and `cps abort` then take another runner:

```sh
cps apply --root IMAGE --trigger-sandbox=landlock plan.json
```

CPS copies each directory that holds an output, swaps the copies into the image while the handler runs, and then puts the original directories back and commits declared outputs from the copies. The handler runs in a `chroot` of the image under a Landlock domain that can write only to the copies and `$TMPDIR`. The seccomp filter, the environment, and the checks on what it wrote are the same, and CPS kills any process it leaves behind. An interrupted run is undone by `cps resume` or `cps abort`, with either runner.

It takes Linux 6.12, `CAP_SYS_CHROOT` in the caller's user namespace, and, if the caller has a Landlock domain, permission to read, execute, and write beneath the image.

CPS cannot mount what handlers expect, so mount it at the image's `/proc` and `/dev` before the caller is confined. Only this runner accepts an image with mounts there. `systemd-hwdb` fails without `/proc`, and many scripts need `/dev/null`, the only device a handler may write to.

A handler has fewer guarantees than under Bubblewrap:

- `/tmp` is the image's own and read-only. `HOME` and `TMPDIR` name a private directory instead.
- It can read the whole image, including CPS state, `/root`, and `/home`.
- Landlock does not cover modes, owners, or timestamps. CPS fails the transaction if a handler changes them on a packaged path, but does not notice on other files.
- The copies are free on Btrfs and XFS. Other filesystems copy the data, which is slow for large directories such as `usr/lib/modules`.

## Reruns, resume, and abort

`cps trigger list` shows an image's active triggers and their outputs. `cps trigger run PACKAGE:NAME` runs a trigger on demand, such as after an administrator changes an `/etc` file it reads, as a transaction of its own: triggers that watch its outputs run after it, and a run that regenerates the initramfs re-prepares the kernel and is staged like any other boot change. It refuses a trigger that no installed package declares.

```sh
sudo cps trigger run system/dracut:initramfs
cps trigger run --root IMAGE system/dracut:initramfs
```

Triggers are journaled so interrupted or failing transactions recover cleanly. If a trigger fails, fix the issue and run `cps resume` (with `--root` for an inactive image); already-completed triggers are skipped and any interrupted trigger runs again.

If you run `cps abort` instead, CPS restores the previous files and runs whichever triggers are needed to restore the committed state—rerunning triggers for restored watched files or restored packages, deleting outputs of newly added triggers, and re-preparing the committed kernel if an abort trigger regenerates its initramfs. See [abort a transaction](../client/images.md#abort-a-transaction).

## Common triggers

| Cache | Handler and arguments | Watch | Output |
| --- | --- | --- | --- |
| GSettings schemas | `usr/bin/glib-compile-schemas` `usr/share/glib-2.0/schemas` | `usr/share/glib-2.0/schemas/*.xml` | `usr/share/glib-2.0/schemas/gschemas.compiled` |
| Icon themes | script running `gtk-update-icon-cache` per theme | `usr/share/icons/**` | `usr/share/icons/*/icon-theme.cache` |
| MIME database | `usr/bin/update-mime-database` `usr/share/mime` | `usr/share/mime/packages/*.xml` | one `output` per generated name (e.g. `usr/share/mime/mime.cache`, `usr/share/mime/application`) |
| Desktop entries | `usr/bin/update-desktop-database` `usr/share/applications` | `usr/share/applications/*.desktop` | `usr/share/applications/mimeinfo.cache` |
| Fonts | `usr/bin/fc-cache` `--system-only` (built with `--with-cache-dir=/usr/lib/fontconfig/cache`) | `usr/share/fonts/**` | `usr/lib/fontconfig/cache` |
| GIO modules | `usr/bin/gio-querymodules` `usr/lib/gio/modules` | `usr/lib/gio/modules/*.so` | `usr/lib/gio/modules/giomodule.cache` |
| Pixbuf loaders | `usr/bin/gdk-pixbuf-query-loaders` `--update-cache` | `usr/lib/gdk-pixbuf-2.0/2.10.0/loaders/*.so` | `usr/lib/gdk-pixbuf-2.0/2.10.0/loaders.cache` |
| Certificates | `usr/bin/update-ca-trust` | `usr/share/pki/ca-trust-source/**` | `etc/pki/ca-trust/extracted` |
| Manual pages | `usr/bin/mandb` `--quiet` (`MANDB_MAP /usr/share/man /usr/lib/man-db/index`) | `usr/share/man/**` | `usr/lib/man-db/index` |
| Module dependencies | script running `depmod` for each `usr/lib/modules/*` | `usr/lib/modules/*/kernel/**`, `updates/**`, `extra/**` | `usr/lib/modules/*/modules.*` |
| Library cache | `usr/bin/ldconfig` | `usr/lib/*.so.*` | `etc/ld.so.cache` |
| Hardware database | `usr/bin/systemd-hwdb` `--strict` `update` | `usr/lib/udev/hwdb.d/*.hwdb` | `etc/udev/hwdb.bin` |

> **Tip:** Relocate caches that upstream defaults to `/var` (like fontconfig and man-db) under `/usr`, since triggers cannot write to shared `/var`. If a cache genuinely belongs in `/var`, rebuild it at runtime with a systemd timer or service instead.

Images that only use default linker directories do not need an `ldconfig` trigger; add one in glibc if your image uses `ld.so.conf` directories.

## Reload services

To reload or restart running `.service` units when watched config or rule files change without generating files, omit `run` and `output`:

```kdl
trigger "rules" {
    watch "usr/lib/udev/rules.d/*.rules"
    reload "systemd-udevd.service"
}
```

On a live system, CPS runs `systemctl try-reload-or-restart` for `reload` and `systemctl try-restart` for `restart` (`restart` wins if both name the same unit), journaled alongside other live jobs. Offline and staged images skip live reloads because the next boot picks up the updated files automatically.

## Regenerate the hardware database

The `system/systemd` package ships `systemd-hwdb` and declares the trigger compiling every package's fragments; packages that only drop files into `usr/lib/udev/hwdb.d` need no trigger of their own:

```kdl
schema-version 1 kind="package-manifest"
package "system/systemd" publisher="canopa" version="262.1-1" {
    dir "etc/udev" mode="0755"
    file "usr/bin/systemd-hwdb" mode="0755"
    trigger "hwdb" {
        run "usr/bin/systemd-hwdb" "--strict" "update"
        watch "usr/lib/udev/hwdb.d/*.hwdb"
        output "etc/udev/hwdb.bin"
    }
}
```

Ship `dir "etc/udev"` so the overlay has a parent directory, and do not ship `etc/udev/hwdb.bin` because the trigger owns that output path.

## Generate an initramfs

A package shipping an initramfs generator (dracut, mkinitcpio, or a custom tool) declares a trigger that outputs the per-kernel initramfs consumed by [kernel-install](systemd.md#kernel-packages):

```kdl
schema-version 1 kind="package-manifest"
package "system/mkinitrd" publisher="canopa" version="1.0.0-0" {
    file "usr/libexec/canopa/mkinitrd" mode="0755"
    trigger "initramfs" timeout=900 {
        run "usr/libexec/canopa/mkinitrd"
        watch "usr/lib/modules/**"
        watch "usr/lib/firmware/**"
        watch "etc/crypttab"
        watch "usr/share/kbd/keymaps/**"
        output "usr/lib/modules/*/initrd"
    }
}
```

The handler writes `usr/lib/modules/RELEASE/initrd` for every installed kernel; kernel packages omit `initrd=#true` and do not ship an `initrd` file. A package that ships a prebuilt initramfs at that path instead conflicts with the trigger; with an `exclude` between the two, installing either replaces the other, and the package's file takes the place of the trigger's output. Whenever the trigger runs, CPS re-prepares the selected kernel with the generated initramfs and records its digest for `boot activate` verification. Because `output` touches `usr/lib/modules`, transactions running this trigger are staged in a new boot environment automatically.
