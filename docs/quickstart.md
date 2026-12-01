# Quickstart

[Documentation](README.md) · [Concepts](concepts.md) ·
[Clients](client/README.md)

This guide covers the everyday commands you need on a CPS-managed Linux
machine: finding and installing software, keeping your system up to date, and
rolling back if a change causes trouble.

## Find and install a package

Start by searching the catalogs your system trusts. Search matches package
names and summaries without requiring root privileges:

```sh
cps search htop
```

Package names use a category prefix, like `apps/htop` or `library/sqlite`. To
read a package's description, version, license, and dependencies before
installing it, run `cps info`:

```sh
cps info apps/htop
```

When you are ready to install it, run `cps install` with `sudo`:

```sh
sudo cps install apps/htop
```

Before downloading or writing anything, CPS resolves dependencies and shows you
a summary of what will change: packages to add or update, services that will
reload or restart, triggers that will run, and whether the change applies live
or requires a reboot. Confirm once, and CPS verifies every file against its
signed manifest before committing the update.

Removing software works the same way. `cps remove` uninstalls a package (as
long as nothing else still depends on it), and `cps autoremove` cleans up
dependencies that were only installed automatically and are no longer needed:

```sh
sudo cps remove apps/htop
sudo cps autoremove
```

## Keep your system up to date

To see whether updates are available without changing anything, run
`cps upgrade --check` (or `--dry-run` to preview the full transaction):

```sh
sudo cps upgrade --check
sudo cps upgrade
```

How an upgrade applies depends on what it touches:

- **Ordinary updates apply live.** Before changing any file on your running
  root, CPS automatically takes a Btrfs snapshot backup (`Canopa backup`). It
  then writes libraries before the programs that use them, runs any needed
  triggers, and restarts affected services. Restart open interactive
  applications to pick up their new binaries.
- **System and kernel updates stage for the next boot.** If an upgrade updates
  the kernel, initramfs, bootloader, core runtime, or any package marked as
  needing a reboot, CPS leaves your running root untouched. Instead, it clones
  your root into a new Btrfs snapshot, applies the upgrade there, and schedules
  it as a **trial** for the next reboot.

When you reboot cleanly (`systemctl reboot`), CPS merges any edits you made in
`/etc` since staging into the trial, then boots the new snapshot. Once the
machine comes up and passes its boot health check, the trial is automatically
blessed as your new default. If it fails to boot or fails its health check, the
bootloader automatically returns to your previous working system.

## Check status, recover, and roll back

If you ever want to see what is happening on your system — whether a staged
reboot is waiting, when your mirrors were last refreshed, or whether a live
update was interrupted — run `cps status`:

```sh
cps status
```

If a live update was interrupted (for instance by a power cut or a service that
failed to start), CPS refuses new changes until you decide how to finish it.
Run `sudo cps resume` to complete the update once the problem is fixed, or
`sudo cps abort` to cleanly revert the running root back to how it was before
the change started.

If a completed update misbehaves after the fact, you can switch back to a
previous boot environment at any time:

```sh
cps boot list
sudo cps boot rollback
```

`cps boot list` shows every registered environment, including automatic backups
taken before live updates. `cps boot rollback` selects the previous known-good
fallback for the next boot (or pass a specific environment name or ID to
`sudo cps boot activate`). If a staged trial is waiting for reboot and you
change your mind, cancel it with `sudo cps boot discard-trial`.

## Where to go next

- [Manage a running system](client/system.md) — Deep dive into upgrades, held packages, staged reboots, kernel handover, livepatches, and repairs.
- [Find and inspect packages](client/queries.md) — Search by filename, check which package owns a file, and trace why a package is installed.
- [Configure an image](client/configuration.md) — Freeze a package version, toggle optional content like man pages or debug symbols, and review `/etc` updates.
- [Concepts and vocabulary](concepts.md) — Understand how images, facets, boot environments, and trust roots fit together.

---

## Try CPS in a disposable directory

If you do not have a CPS-managed machine yet and want to experiment from a
source checkout on another Linux distribution, you can run a complete local
test in a temporary directory without root privileges. You need the
[CPS build prerequisites](developer/README.md#build-cps) and `openssl` with
Ed25519 support.

Run these commands from the root of the CPS repository. They compile `cps`,
create a throwaway signing key and local repository, publish a one-file test
package, install it into an empty directory image, and verify the result:

```sh
cargo build --locked --bin cps
cps="$PWD/target/debug/cps"
work=$(mktemp -d)
cd "$work"

mkdir -p proto/usr/share/cps-demo
printf 'Hello from Canopa\n' > proto/usr/share/cps-demo/hello

openssl genpkey -algorithm ED25519 -outform DER -out private.der
"$cps" repo trust init --repo repo --publisher canopa --key private.der

cat > hello.kdl <<'MANIFEST'
schema-version 1 kind="package-manifest"
package "demo/hello" publisher="canopa" version="1.0.0-0" {
    file "usr/share/cps-demo/hello" mode="0644"
}
MANIFEST

cat > image.kdl <<'CONFIG'
schema-version 1 kind="image-config"
publisher "canopa" {
    repository "repo"
    trust-root "repo/trust/1.json"
}
CONFIG

"$cps" publish manifests --repo repo --proto proto --key private.der hello.kdl
"$cps" image create --root image --config image.kdl
"$cps" install --root image -y demo/hello
"$cps" verify --root image --pristine
cat image/usr/share/cps-demo/hello
```

You should see `Hello from Canopa`. Everything lives inside `$work` and is
owned by your user account. From there, you can explore
[inactive images](client/images.md), [package queries](client/queries.md), or
[writing manifests](maintainer/manifests.md).
