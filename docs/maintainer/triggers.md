# Regenerate shared caches with triggers

[Documentation](../README.md) · [Package maintainers](README.md) ·
[systemd and kernel actions](systemd.md)

Many Linux subsystems compile one shared file from inputs dropped in by dozens of packages: GSettings schemas, icon and MIME caches, the udev hardware database, kernel module dependency lists, or an initramfs. Because CPS has no install scripts, a **trigger** is the single mechanism for rebuilding those derived files.

The package that ships the cache-building tool declares the trigger. Packages that only drop in data files (like a `.desktop` file or a `.hwdb` fragment) need no trigger declaration at all. CPS runs each trigger at most once per transaction, after all files are written, inside a tight sandbox that can only touch the output paths the trigger declared.

## On this page

- [Declare a trigger](#declare-a-trigger)
- [When triggers run](#when-triggers-run)
- [Generated paths](#generated-paths)
- [Write a handler](#write-a-handler)
- [Reruns, resume, and abort](#reruns-resume-and-abort)
- [Common triggers](#common-triggers)
- [Reload services](#reload-services)
- [Regenerate the hardware database](#regenerate-the-hardware-database)
- [Generate an initramfs](#generate-an-initramfs)

## Declare a trigger

Add a `trigger` block inside the `package` node of the package that ships the handler executable. Here is how GLib recompiles GSettings schemas whenever any package changes a schema file:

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

Each child node defines part of the trigger contract:

| Node | Meaning |
| --- | --- |
| `trigger NAME` | Unique trigger name within the package. Optional `timeout=SECONDS` overrides the 300-second default. |
| `run HANDLER ARG...` | Executable shipped by the same package, plus fixed string arguments. Paths are image-relative and the handler starts in `/`. |
| `watch PATTERN` | One or more path patterns whose changes fire the trigger. |
| `output PATTERN` | Paths the handler generates. Matching a directory covers everything inside it. |
| `reload UNIT`, `restart UNIT` | Services to reload or restart after a live run, if they are active. |

`watch` and `output` use the same [build pattern](builds.md#patterns) syntax: `*` and `?` match within a single path component, `**` matches whole components, and any matched path also covers everything beneath it.

A trigger inherits the facet and variant selection of its handler file, so if an image deselects the handler, the trigger disappears with it. Triggers cannot carry facet or variant selectors of their own and never add package dependencies. A trigger without `run` only [reloads or restarts services](#reload-services) and declares no outputs.

<details markdown="1">
<summary>Trigger syntax and validation limits</summary>

- `trigger NAME`: unique within the package, up to 64 bytes, starting with a lowercase ASCII letter or digit and containing only lowercase ASCII letters, digits, `.`, `_`, and `-`.
- `timeout`: accepts `1` to `3600` seconds (default `300`).
- `run`: `HANDLER` must be an immutable, executable `file` action in the same package (not `preserve=#true` configuration). Accepts up to 64 fixed string arguments, each up to 4096 bytes.

</details>

## When triggers run

After writing all package files in a transaction, CPS runs a trigger once if any of these happened:

- A package added, changed, or removed a watched path (including through a facet or variant change).
- The trigger's own package was installed or upgraded.
- Another trigger running in the same transaction generated a path this trigger watches.

Triggers only react to paths managed by CPS packages. Local administrator edits under `/etc` do not fire a trigger.

### Execution order

CPS schedules triggers at a fixed point in every transaction:

1. Package files are written.
2. `sysusers`, `tmpfiles`, and `preset` actions run so handlers can rely on newly created accounts.
3. Triggers run. Any trigger that watches another trigger's outputs runs after it, with package and trigger names breaking ties. If triggers form a watch cycle, the plan fails.
4. `kernel-install` runs so a trigger-generated initramfs is ready for boot preparation.

The transaction plan lists each scheduled trigger as `Run trigger PACKAGE:NAME`.

## Generated paths

Declaring an `output` gives the trigger's package exclusive ownership of every path matching that pattern. Because handlers cannot create directories outside their outputs, always ship the nearest parent directory in the trigger's package (for example, `dir "etc/udev"` for the hardware database).

When the trigger goes away (because its package is removed, its handler is deselected, or an upgrade changes its outputs), CPS cleans up the generated paths automatically.

> **Warning:** Neither `output` nor `watch` can name any path under `var`. `/var` is shared across boot environments and does not belong to any image. Put trigger-rebuilt caches under `/usr` or `/etc`, or rebuild `/var` caches at runtime with a systemd service or timer.

> **Note:** An output covering a boot-sensitive path such as `usr/lib/modules` makes the trigger a **boot trigger**. Any transaction that runs or removes a boot trigger (including the install that introduces it) requires a staged boot environment; attempting it live tells you staging is required.

<details markdown="1">
<summary>Ownership, path restrictions, symlinks, and verification rules</summary>

- No overlapping ownership: publication fails if a trigger's `output` covers a path shipped by the same package. A transaction plan fails if another package ships a path inside an `output`, or if two triggers declare overlapping outputs. Ship the file from the trigger's package or narrow the pattern.
- Restricted locations: every `output` must live inside a directory other than the image root, `usr`, `usr/lib`, or `usr/lib/sysimage`. Outputs cannot reach `.cps`, CPS state under `usr/lib/sysimage/cps`, sandbox-replaced trees (`proc`, `sys`, `dev`, `run`, `tmp`), or `var`.
- Symlink safety: CPS never follows a symlink to an output. A plan fails if a literal directory in an `output` (such as `lib` in `lib/foo/cache`) is a managed symlink (like `lib -> usr/lib` on a merged `/usr` system); declare the output at the symlink's target instead. A handler fails if an unmanaged symlink stands in for its output directory, and output cleanup skips anything beneath a symlink.
- Verification: `cps verify` does not verify generated contents, `--quick` records no fingerprints for them, and `--pristine` accepts them as owned paths.

</details>

## Write a handler

CPS runs every trigger handler inside [Bubblewrap](https://github.com/containers/bubblewrap) (`/usr/bin/bwrap` on the host applying the transaction) with the target image mounted as `/`. That means the handler runs the image's own binaries, and any package shipping CPS itself should depend on Bubblewrap.

> **Tip:** Make handlers idempotent. Rebuild every declared output from the image's current files (the way standard cache tools already do), and remove outputs whose inputs are gone. CPS may run your handler on files it has already processed or after its previous outputs were cleared.

### Sandbox filesystem and overlay confinement

Inside the sandbox, the entire target image is mounted read-only. Each directory holding a declared output is mounted as an overlay, and when the handler exits, CPS commits only changes that match the trigger's `output` patterns. If the handler writes, deletes, or modifies anything outside its declared outputs, the trigger fails and none of its changes reach the image.

> **Warning:** Always write output files in full. An overlay entry that records only a metadata change (like `chmod`) or a rename (such as metadata-only copies or redirected directories) fails the trigger, because the underlying contents stay outside the overlay.

<details markdown="1">
<summary>Ephemeral and hidden paths inside the trigger sandbox</summary>

- `/proc`, `/dev`, and empty `/tmp`, `/run`, and `/var` are private to the handler and discarded on exit. Your handler sees the same empty `/var` whether running live or against an inactive image.
- `/sys`, `/home`, `/root`, `/boot`, `/efi`, `/mnt`, `/media`, `/lost+found`, and `/usr/lib/sysimage/cps` are hidden from the handler.

</details>

### Output file limits and sandbox restrictions

Handlers run with no network, a private PID namespace, a minimal environment, and a seccomp filter that blocks creating sockets, so a handler cannot contact a running daemon over a UNIX socket even as root. Generated files are capped in size and stripped of special permission bits and file capabilities.

<details markdown="1">
<summary>Exact sandbox limits, environment variables, and privileges</summary>

- Generated files can be at most 4 GiB. Outputs cannot be special files (FIFOs, sockets, or devices), and modes are masked to `0777` (no setuid, setgid, sticky bits, or file capabilities).
- Hostname is `cps-trigger`, and seccomp blocks socket creation while still allowing `socketpair` for stream and sequenced-packet sockets.
- Only `PATH=/usr/sbin:/usr/bin`, `LC_ALL=C`, `LANG=C`, `TZ=UTC`, `HOME=/tmp`, `TMPDIR=/tmp`, and `CPS_TRIGGER=PACKAGE:NAME` are set. Standard output and error go to CPS's standard error.
- In offline images and staged boot environments, an unprivileged CPS runs the handler as root inside a user namespace (so generated files belong to the calling user). On a live system, or when CPS runs as root, the handler runs as root with only `CAP_CHOWN`, `CAP_DAC_OVERRIDE`, and `CAP_FOWNER`.

</details>

## Reruns, resume, and abort

Triggers are journaled so an interrupted or failing transaction can always recover cleanly.

If a trigger fails, the transaction stays pending. Fix the problem and run `cps resume` (adding `--root` for an inactive image) to run the remaining triggers. Because CPS records each completed trigger in the journal, finished ones are skipped while anything interrupted before its journaled success runs again.

If you run `cps abort` instead, CPS restores the previous files and runs whichever triggers are needed to get back to the committed package set: triggers whose watched files were restored run again, outputs of newly added triggers are deleted, and triggers that the aborted transaction had removed run again for their restored package. Abort triggers are journaled too, so an interrupted abort picks up where it left off on the next `abort` or `resume`. If an abort trigger regenerates the committed kernel's initramfs, CPS re-prepares that kernel automatically. See [abort a transaction](../client/images.md#abort-a-transaction).

## Common triggers

Use this table as a reference when packaging standard desktop and system tools:

| Cache | Handler and arguments | Watch | Output |
| --- | --- | --- | --- |
| GSettings schemas | `usr/bin/glib-compile-schemas` `usr/share/glib-2.0/schemas` | `usr/share/glib-2.0/schemas/*.xml` | `usr/share/glib-2.0/schemas/gschemas.compiled` |
| Icon themes | a script that runs `gtk-update-icon-cache` for each theme | `usr/share/icons/**` | `usr/share/icons/*/icon-theme.cache` |
| MIME database | `usr/bin/update-mime-database` `usr/share/mime` | `usr/share/mime/packages/*.xml` | one `output` for each generated name, such as `usr/share/mime/mime.cache` and `usr/share/mime/application` |
| Desktop entries | `usr/bin/update-desktop-database` `usr/share/applications` | `usr/share/applications/*.desktop` | `usr/share/applications/mimeinfo.cache` |
| Fonts | `usr/bin/fc-cache` `--system-only`, with fontconfig built with `--with-cache-dir=/usr/lib/fontconfig/cache` | `usr/share/fonts/**` | `usr/lib/fontconfig/cache` |
| GIO modules | `usr/bin/gio-querymodules` `usr/lib/gio/modules` | `usr/lib/gio/modules/*.so` | `usr/lib/gio/modules/giomodule.cache` |
| Pixbuf loaders | `usr/bin/gdk-pixbuf-query-loaders` `--update-cache` | `usr/lib/gdk-pixbuf-2.0/2.10.0/loaders/*.so` | `usr/lib/gdk-pixbuf-2.0/2.10.0/loaders.cache` |
| Certificates | `usr/bin/update-ca-trust` | `usr/share/pki/ca-trust-source/**` | `etc/pki/ca-trust/extracted` |
| Manual pages | `usr/bin/mandb` `--quiet`, with `MANDB_MAP /usr/share/man /usr/lib/man-db/index` in `man_db.conf` | `usr/share/man/**` | `usr/lib/man-db/index` |
| Module dependencies | a script that runs `depmod` for each `usr/lib/modules/*` | `usr/lib/modules/*/kernel/**`, `usr/lib/modules/*/updates/**`, `usr/lib/modules/*/extra/**` | `usr/lib/modules/*/modules.*` |
| Library cache | `usr/bin/ldconfig` | `usr/lib/*.so.*` | `etc/ld.so.cache` |
| Hardware database | `usr/bin/systemd-hwdb` `--strict` `update` | `usr/lib/udev/hwdb.d/*.hwdb` | `etc/udev/hwdb.bin` |

> **Tip:** Relocate caches that upstream tools default to `/var` (like fontconfig and man-db) under `/usr` as shown above, because triggers cannot write to shared `/var`. If a cache genuinely belongs in `/var`, let a systemd service or timer rebuild it at runtime instead (the way `man-db.timer` handles `/var/cache/man`).

Images that only use the runtime linker's default search directories do not need a library cache. If your image uses `ld.so.conf` directories, put the `ldconfig` trigger in the glibc package.

## Reload services

To reload or restart running services when watched config or rule files change without generating any files, omit `run` and `output`:

```kdl
trigger "rules" {
    watch "usr/lib/udev/rules.d/*.rules"
    reload "systemd-udevd.service"
}
```

On a live system, CPS runs `systemctl try-reload-or-restart` for `reload` units and `systemctl try-restart` for `restart` units after the systemd manager reload and any service restarts triggered by file changes. Only `.service` units are accepted, and if both `restart` and `reload` name the same service in one transaction, `restart` wins.

These actions are journaled alongside other live jobs so `cps resume` finishes them if interrupted. Offline and staged images have no running services; the next boot picks up the updated files automatically.

## Regenerate the hardware database

The `system/systemd` package ships `systemd-hwdb` and declares the trigger that compiles every package's hardware database fragments. Packages that only drop files into `usr/lib/udev/hwdb.d` need no trigger of their own:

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

Notice two details: the package ships `dir "etc/udev"` so the handler's overlay has a parent directory to write into, and it does not ship `etc/udev/hwdb.bin` because the trigger owns that output path.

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

The handler writes `usr/lib/modules/RELEASE/initrd` for every installed kernel. Kernel packages omit `initrd=#true` and do not ship an `initrd` file (shipping one would conflict with the generator, so an image uses one approach or the other).

Whenever the trigger runs, CPS re-prepares the selected kernel with the newly generated initramfs and records its digest alongside the boot artifacts, which `boot activate` later verifies just like a packaged initramfs. Because `output` touches `usr/lib/modules`, any transaction that runs this trigger is staged in a new boot environment automatically.

### Testing triggers

Run `cargo build`, then run [`tests/triggers.sh`](../../tests/triggers.sh) to test trigger ordering, sandbox confinement, recovery, aborts, cleanup on removal, and initramfs generation. Run [`tests/hwdb-trigger.sh`](../../tests/hwdb-trigger.sh) to test the hardware database trigger against the host's `systemd-hwdb`.
