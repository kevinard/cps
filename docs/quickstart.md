# Quickstart

[Documentation](README.md) · [Concepts](concepts.md) ·
[Clients](client/README.md)

Everyday commands on a CPS-managed Linux machine: finding and installing
software, keeping the system up to date, and rolling back if something goes
wrong.

## Find and install a package

Search trusted catalogs by name or summary (no `sudo` required), inspect a
package, and install it:

```sh
cps search htop
cps info apps/htop
sudo cps install apps/htop
```

Package names use a category prefix such as `apps/htop` or `library/sqlite`.
Before downloading or writing files, `cps install` previews the transaction —
packages to add or update, service restarts, triggers, and whether a reboot is
needed — then verifies every file against its signed manifest.

Remove a package and clean up unused automatic dependencies the same way:

```sh
sudo cps remove apps/htop
sudo cps autoremove
```

## Keep your system up to date

Check for available updates, then apply them:

```sh
sudo cps upgrade --check
sudo cps upgrade
```

How an upgrade applies depends on what it changes:

- **Ordinary updates apply live.** CPS saves a Btrfs backup snapshot first,
  updates files in dependency order, runs any needed triggers, and restarts
  affected services. Restart open interactive apps to pick up new binaries.
- **Kernel and core system updates stage for the next boot.** CPS clones your
  root into a fresh Btrfs snapshot, applies the upgrade there, and arms it as a
  **trial**. On clean reboot (`systemctl reboot`), CPS merges any recent `/etc`
  edits into the trial; if the new boot passes its health check, it becomes your
  default, otherwise the bootloader falls back to your previous working system.

## Check status, recover, and roll back

Run `cps status` to check for a pending reboot, mirror freshness, or an
interrupted update:

```sh
cps status
```

If a live update stops partway through (for example after a power cut or a
failing service), finish it with `sudo cps resume` or revert cleanly with
`sudo cps abort`.

To undo the last completed change, live or staged, select the environment from
before it and reboot:

```sh
sudo cps boot rollback
sudo systemctl reboot
```

CPS prints what the rollback undoes; add `--dry-run` to see it first. To go
back further, pick an environment from `cps boot list` with
`sudo cps boot activate ID`. Cancel a pending trial with
`sudo cps boot discard-trial`.

## Where to go next

- [Manage a running system](client/system.md) — Held packages, staged reboots, kernel handover, livepatches, and repairs.
- [Find and inspect packages](client/queries.md) — File search, package ownership, and dependency tracing.
- [Configure an image](client/configuration.md) — Freezes, facets, variants, and `/etc` config updates.
- [Concepts and vocabulary](concepts.md) — How images, facets, boot environments, and trust roots fit together.

---

## Try CPS in a disposable directory

Without a CPS-managed machine, you can still try CPS locally from a source
checkout without root privileges. You need the
[CPS build prerequisites](developer/README.md#build-cps) and `openssl` with
ML-DSA-65 (or Ed25519) support.

From the repository root, this builds `cps`, creates a throwaway signing key and
local repository, publishes a one-file package, installs it into an empty
directory image, and verifies it:

```sh
cargo build --locked --bin cps
cps="$PWD/target/debug/cps"
work=$(mktemp -d)
cd "$work"

mkdir -p proto/usr/share/cps-demo
printf 'Hello from Canopa\n' > proto/usr/share/cps-demo/hello

openssl genpkey -algorithm ML-DSA-65 -outform DER -out private.der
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

Everything stays inside `$work` under your user account. From here, explore
[inactive images](client/images.md), [package queries](client/queries.md), or
[writing manifests](maintainer/manifests.md).
