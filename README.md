# Canopa Package System

The Canopa Package System (CPS) is a transactional Linux package manager written
in Rust and inspired by illumos IPS. It pairs declarative, script-free packages
with cryptographically signed catalogs, Btrfs boot environments, and
reproducible builds.

```sh
cps search htop
sudo cps install apps/htop
sudo cps upgrade
sudo cps boot rollback
```

## What makes CPS different

- **Recoverable transactions.** Every install, upgrade, or removal is planned,
  previewed, and verified before touching disk. Interrupted changes can be
  finished with `cps resume` or cleanly undone with `cps abort`, and every
  managed file can be verified offline with `cps verify`.
- **Automatic Btrfs boot environments and rollback.** Ordinary updates apply
  live after saving a snapshot backup. Kernel and core system updates stage into
  a fresh Btrfs snapshot and boot as a trial — blessed automatically if the
  health check passes, or rolled back on its own if it fails.
- **No package install scripts.** Packages declare files, dependencies, systemd
  units, accounts, and confined Bubblewrap triggers in KDL manifests instead of
  running arbitrary shell scripts as root.
- **Signed end to end.** Publishers sign catalogs under a rotating trust root
  (with optional threshold keys and HSM/KMS signers), mirrors verify transport
  and freshness with TUF, and offline sandboxed builds produce verifiable
  attestations.

See the complete [Features](docs/features.md) list for everything CPS supports,
including signed release profiles, facets and variants, kernel livepatches,
offline GPT disk images, and direct Git installs.

## Documentation

- [Quickstart](docs/quickstart.md) — everyday commands on a CPS system, plus a
  rootless disposable walkthrough from a source checkout.
- [Features](docs/features.md) — full capability index with direct links to each
  guide.
- [Concepts and vocabulary](docs/concepts.md) — plain-English tour of images,
  transactions, boot environments, facets, and trust roots.
- [Full documentation](docs/README.md) — guides for [clients](docs/client/README.md),
  [package maintainers](docs/maintainer/README.md),
  [publishers](docs/publisher/README.md), [setups](docs/setups/README.md), and
  [developers](docs/developer/README.md).
- [CLI reference and formats](docs/reference/README.md) — command lookup,
  section-1 man pages, `--json` output, exit statuses, and exact format specs.

## Building from source

Build CPS from a checkout (see [Build CPS](docs/developer/README.md#build-cps)
for prerequisites and tests):

```sh
cargo build --locked --bin cps
```

You can also build a local, searchable HTML version of the documentation and
man pages (see [Build the HTML manual](docs/developer/README.md#build-the-html-manual)):

```sh
python3 docs/website/build.py --output target/docs
```

Want to try CPS on another Linux distribution without root? Follow
[Try CPS in a disposable directory](docs/quickstart.md#try-cps-in-a-disposable-directory).

## License

[MIT](LICENSE)
