# Develop CPS

[Documentation](../README.md) · [Concepts](../concepts.md) ·
[CLI reference](../reference/README.md)

Build CPS from a fresh checkout, find your way around the codebase, and run the
lints, tests, and benchmarks. For QEMU boot tests and signed package fixtures,
see [Test boot and rollback in a VM](boot-tests.md) and
[Build signed packages for tests](build-fixtures.md).

## On this page

- [Build CPS](#build-cps)
  - [Prerequisites](#prerequisites)
  - [Build the binaries](#build-the-binaries)
- [Build the HTML manual](#build-the-html-manual)
- [Code layout](#code-layout)
- [Internal records](#internal-records)
- [Run the unit tests](#run-the-unit-tests)
  - [Run the CI lints locally](#run-the-ci-lints-locally)
  - [Optional host tools for unit tests](#optional-host-tools-for-unit-tests)
  - [Crash interruption hooks](#crash-interruption-hooks)
- [Install test dependencies](#install-test-dependencies)
- [Run the shell scenarios](#run-the-shell-scenarios)
  - [Binary override variables](#binary-override-variables)
  - [Run the full shell suite](#run-the-full-shell-suite)
  - [Scenario reference](#scenario-reference)
- [Measure performance](#measure-performance)
  - [Catalog and mirror benchmark](#catalog-and-mirror-benchmark)
  - [Transaction and verification benchmark](#transaction-and-verification-benchmark)

## Build CPS

### Prerequisites

Build CPS on Linux with `/proc` mounted and kernel support for `openat2`. You
need:

- Rust 1.99 or later (`Cargo.toml` sets `rust-version = "1.99"`, and
  [`rust-toolchain.toml`](../../rust-toolchain.toml) picks the exact CI
  toolchain, Clippy, and `rustfmt` automatically under `rustup`).
- A C linker, `pkg-config`, and the development libraries for SQLite and
  `libseccomp`.

For the exact pinned CI environment, see the [CI Dockerfile](../../ci/Dockerfile)
and [Rust archive hashes](../../ci/rust-dist.sha256).

### Build the binaries

From the checkout root, build the debug binary and verify it runs:

```sh
cargo build --locked --bin cps
target/debug/cps --version
```

You can also build the optimized release binary (`target/release/cps`) or the
disposable TUF signer (`target/debug/examples/tuf-fixture`) used by mirror and
VM tests:

```sh
cargo build --locked --release --bin cps
cargo build --locked --example tuf-fixture
```

> **Note:** Release binaries do not come from CI. CPS builds and signs itself
> from [`packaging/cps-build.kdl.in`](../../packaging/cps-build.kdl.in) so
> every release carries the same signed provenance as any other package. See
> [Build the CPS package fixture](build-fixtures.md#building-cps-itself) to run
> that pinned packaging and attestation workflow.

## Build the HTML manual

With Python 3.11 or newer, create a virtual environment, install the Markdown
renderer, and build the site from the checkout root:

```sh
python3 -m venv target/docs-venv
target/docs-venv/bin/python -m pip install -r docs/website/requirements.txt
target/docs-venv/bin/python docs/website/build.py
```

Open `target/docs/index.html` directly, or start a local preview server and
visit [http://127.0.0.1:8000/](http://127.0.0.1:8000/):

```sh
python3 -m http.server --bind 127.0.0.1 --directory target/docs 8000
```

Editing the Markdown chapters updates both the repository docs and the website.
`build.py` validates local links and anchors, renders all section 1 CLI man
pages into searchable HTML, and deletes stale files from earlier runs in the
same output directory. Pass `--output DIR` to write elsewhere, or
`--repository URL` and `--branch NAME` to override source link targets.

> **Tip:** After changing CLI arguments or help text,
> [regenerate the man pages](../reference/README.md#regenerate-the-man-pages)
> and update affected guide examples so the HTML manual stays in sync.

## Code layout

[`src/main.rs`](../../src/main.rs) calls straight into
[`src/cli.rs`](../../src/cli.rs), which parses arguments and dispatches to the
subsystems below. The crate compiles as a library so the binary and integration
tests share code, but nothing is a public API: internal items are `pub(crate)`,
unreachable `pub` items trigger warnings, and test-only helpers sit behind
`cfg(test)` so dead-code checks stay strict.

At a high level, the tree breaks down into:

- **Core types and KDL:** [`src/model.rs`](../../src/model.rs) and
  [`src/kdl_format.rs`](../../src/kdl_format.rs)
- **Planning, applying, and verifying:** [`src/plan/`](../../src/plan),
  [`src/apply.rs`](../../src/apply.rs), [`src/triggers.rs`](../../src/triggers.rs),
  [`src/verify.rs`](../../src/verify.rs), and [`src/image/`](../../src/image)
- **Repositories, mirrors, and signing:** [`src/repo.rs`](../../src/repo.rs) and
  [`src/repo/`](../../src/repo)
- **Builds and provenance:** [`src/build/`](../../src/build),
  [`src/orchestrate.rs`](../../src/orchestrate.rs), and
  [`src/attestation.rs`](../../src/attestation.rs)
- **Boot environments and kernel updates:** [`src/boot/`](../../src/boot) and
  [`src/kernel/`](../../src/kernel)
- **Tests:** unit tests live in each module, with cross-module suites in
  [`src/tests.rs`](../../src/tests.rs) and [`src/tests/`](../../src/tests)

<details markdown="1">
<summary>Full module map (all subsystems)</summary>

| Area | Modules |
| --- | --- |
| Package model: manifests, actions, versions, facet and variant selection, licence and homepage metadata, recorded-byte digests | [`src/model.rs`](../../src/model.rs), [`src/model/version.rs`](../../src/model/version.rs), [`src/model/selection.rs`](../../src/model/selection.rs), [`src/model/metadata.rs`](../../src/model/metadata.rs), [`src/model/recorded.rs`](../../src/model/recorded.rs) |
| KDL documents: manifests, recipes, image and toolchain configs, build trust, Git packages, mirror lists, policies, release files, signer descriptors, worker limits | [`src/kdl_format.rs`](../../src/kdl_format.rs) and [`src/kdl_format/`](../../src/kdl_format) |
| Manifest generation, dependency review, and generated `cap/elf/...` capabilities | [`src/generate.rs`](../../src/generate.rs), [`src/generate/dependencies.rs`](../../src/generate/dependencies.rs), [`src/generate/elf.rs`](../../src/generate/elf.rs) |
| Saved plans, dependency resolution, freezes, renames, repair, and update policy | [`src/plan/mod.rs`](../../src/plan/mod.rs), [`src/plan/resolve.rs`](../../src/plan/resolve.rs) with the SAT solver in [`src/plan/resolve/sat.rs`](../../src/plan/resolve/sat.rs), and the other [`src/plan/`](../../src/plan) modules |
| Dependency order of transaction writes and removals | [`src/plan/order.rs`](../../src/plan/order.rs) |
| Applying, resuming, and aborting transactions, and the ELF regression check | [`src/apply.rs`](../../src/apply.rs), [`src/apply/elf.rs`](../../src/apply/elf.rs) |
| Trigger planning, Bubblewrap handlers, overlays, and generated paths | [`src/triggers.rs`](../../src/triggers.rs) |
| Installed-state verification, including `verify --quick` | [`src/verify.rs`](../../src/verify.rs) |
| Image state, path transitions, publishers, locks, and transaction history | [`src/image/`](../../src/image), with path exchanges in [`src/image/root.rs`](../../src/image/root.rs) |
| Running-system commands and live services | [`src/system.rs`](../../src/system.rs), [`src/systemd.rs`](../../src/systemd.rs) |
| Read-only queries | [`src/query.rs`](../../src/query.rs) |
| Publishing, withdrawals, renames, and catalog validation | [`src/repo.rs`](../../src/repo.rs) |
| Catalog roots and content-addressed shards | [`src/repo/shards.rs`](../../src/repo/shards.rs) |
| Signing keys, envelopes, publisher trust roots, and external signers | [`src/repo/keys.rs`](../../src/repo/keys.rs), [`src/repo/keys/trust.rs`](../../src/repo/keys/trust.rs), [`src/repo/keys/signer.rs`](../../src/repo/keys/signer.rs) |
| Mirror export, TUF signing and refresh, sync, deltas, publisher discovery, and cache pruning | [`src/repo/release.rs`](../../src/repo/release.rs) and [`src/repo/release/`](../../src/repo/release), with [`sign.rs`](../../src/repo/release/sign.rs) for `sign-export` and `refresh-metadata` |
| Release profiles and the ELF profile gate | [`src/repo/profiles.rs`](../../src/repo/profiles.rs) and [`src/repo/profiles/`](../../src/repo/profiles) |
| Rebuild inputs, source archives, and Git snapshots | [`src/repo/rebuild.rs`](../../src/repo/rebuild.rs), [`src/repo/source_archive.rs`](../../src/repo/source_archive.rs), [`src/repo/git_snapshots.rs`](../../src/repo/git_snapshots.rs) |
| Build attestations and builder trust | [`src/attestation.rs`](../../src/attestation.rs) |
| Pinned builds, sandboxing, collected file lists, stripping, debug delta restoration, and Git installs | [`src/build/`](../../src/build), [`src/debug.rs`](../../src/debug.rs), and [`src/git_install.rs`](../../src/git_install.rs) |
| Build order, rebuild plans, and recipe pin refreshes across recipes | [`src/orchestrate.rs`](../../src/orchestrate.rs) |
| Boot environments: Btrfs staging, offline Btrfs disk images, ESP edits, kernels, UKIs | [`src/boot/`](../../src/boot) |
| systemd-boot entries, `loader.conf` ownership, the loader version check, direct UEFI boot, staged handover, management, destruction, and retention | [`src/boot/systemd_boot.rs`](../../src/boot/systemd_boot.rs) with [`policy.rs`](../../src/boot/systemd_boot/policy.rs), [`loader.rs`](../../src/boot/systemd_boot/loader.rs), [`uefi.rs`](../../src/boot/systemd_boot/uefi.rs), [`handover.rs`](../../src/boot/systemd_boot/handover.rs), [`manage.rs`](../../src/boot/systemd_boot/manage.rs), [`destroy.rs`](../../src/boot/systemd_boot/destroy.rs), and [`prune.rs`](../../src/boot/systemd_boot/prune.rs) |
| Kernel livepatches (build, apply, disable, status) and Kexec Handover (KHO/LUO) | [`src/kernel/`](../../src/kernel) |
| Bounded HTTPS transfers and file capabilities | [`src/transport.rs`](../../src/transport.rs), [`src/file_caps.rs`](../../src/file_caps.rs) |
| Cross-module tests | [`src/tests.rs`](../../src/tests.rs) and [`src/tests/`](../../src/tests) |

</details>

## Internal records

Every on-disk record carries an explicit format version or header marker so
newer binaries can diagnose incompatible state cleanly instead of failing
mid-decode.

> **Warning:** [`src/tests/records.rs`](../../src/tests/records.rs) pins the
> JSON shape of saved plans, journals, image state rows, transaction details,
> and every request under [`tests/golden/records`](../../tests/golden/records).
> Treating a change to those shapes as a format bump is mandatory: increment
> the record's format version, keep older records readable, and regenerate the
> golden files with `CPS_UPDATE_GOLDEN=1`.

<details markdown="1">
<summary>Record version markers and formats</summary>

| Record | Version / header marker | Notes |
| --- | --- | --- |
| Image SQLite database | SQLite `user_version` = `1` | CPS refuses to open a database with another schema version. |
| Pending transaction journals | JSON `"format": 1` | Stores the plan and next state as the exact JSON text originally recorded and digests that text rather than re-serializing it, so a later CPS that formats the same values differently still verifies them. CPS reads `"format"` first and reports an unfamiliar format by its plan ID instead of failing to decode the record. |
| Completed transaction details | JSON `"format": 1`, checksum prefix `cps transaction details v1` + newline | History reads the base image, base revision, and request kind of every row, so rows whose other details came from another version still list cleanly. |
| Synchronized mirror cache trust binding | `.tuf/origin` first line `cps mirror cache v1` | Binds a synchronized cache to its TUF origin. |
| Auxiliary JSON records | JSON `"format": 1` | Used by profile retention records, catalog-pinned file indexes, Git snapshot reservations, and mirror signer state. |
| Self-contained catalog archive | Zstandard stream starting with `cps catalog archive v1` | Packs a catalog root and its shards directly into image state. |
| EFI System Partition boot state | Specified separately | See [Format specifications](../reference/formats.md#efi-system-partition-state). |

</details>

## Run the unit tests

Create a local scratch directory under `target/tmp` and run the suite from the
checkout root:

```sh
mkdir -p target/tmp
TMPDIR=$PWD/target/tmp cargo test --locked
```

Filter to a single module or test name by passing it directly, such as
`cargo test --locked tests::transitions` or `cargo test --locked shards`.

### Run the CI lints locally

Before running `cargo test --frozen --all-targets`, CI requires all four checks
below to pass without warnings:

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
RUSTDOCFLAGS='-D warnings' cargo doc --locked --no-deps
python3 ci/check-dependencies.py
```

[`check-dependencies.py`](../../ci/check-dependencies.py) keeps the build on a
single cryptography backend (`aws-lc-rs`). It fails if `ring` enters the
dependency graph or if a crate resolves to a second version missing from
[`duplicate-crates.txt`](../../ci/duplicate-crates.txt); after reviewing an
unavoidable duplicate, accept it with `--update`.

### Optional host tools for unit tests

Unit tests need no root privileges. When these host utilities are installed,
additional tests run automatically; otherwise those specific tests skip:

| Tool | Tests exercised |
| --- | --- |
| `/usr/bin/bwrap` | Trigger handlers in `src/tests/triggers.rs` (needs unprivileged user namespaces and `--overlay-src`; prints `Skipping: trigger handlers need a working /usr/bin/bwrap` when unavailable) |
| `openssl` | External signer tests |
| `ssh-keygen` | Git signature tests |
| `sfdisk` | GPT reader tests with 512-byte and 4096-byte sectors |
| `git`, `ldd` | Git install and trigger fixtures |

> **Note:** On hosts that restrict unprivileged user namespaces (such as Ubuntu
> with AppArmor), `bwrap` cannot start unless you run
> `sysctl -w kernel.apparmor_restrict_unprivileged_userns=0` or install an
> AppArmor profile for `bwrap` like the one in CI. Trigger tests also need a
> Bubblewrap build with `--overlay-src` support.

### Crash interruption hooks

Transaction tests simulate mid-apply crashes by re-executing the test binary as
a worker that exits at a chosen step, then resuming or aborting the transaction.
These environment variables are compiled only into the test binary, have no
effect on `cps`, and are set automatically by the tests.

<details markdown="1">
<summary>Test-only crash hook variables</summary>

| Variable | Effect in the worker |
| --- | --- |
| `CPS_TEST_IMAGE`, `CPS_TEST_PLAN` | Run the worker against this image and saved plan |
| `CPS_TEST_AFTER_PATH` | Exit after writing this path |
| `CPS_TEST_INTERRUPT_STEP` | Exit at a named step: `staged`, `exchanged`, `displaced`, or `published` in a path transition; `triggers` after the trigger runs; or `abort-retired`, `abort-trigger-N`, and `abort-pruned` during an abort |
| `CPS_TEST_NO_EXCHANGE` | Use the fallback without `RENAME_EXCHANGE`, which moves the old object aside first |
| `CPS_TEST_ABORT` | Run `cps abort` instead of apply |

</details>

## Install test dependencies

Install host dependencies once through your distribution's package manager and
keep them on `PATH`. A fresh checkout needs no pre-populated tool copies under
`target/`.

| Scenario | Host dependencies |
| --- | --- |
| Offline disk images | `btrfs-progs`, `dosfstools`, `mtools`, `util-linux` (`sfdisk`), `attr` (`setfattr`, `getfattr`), and OpenSSL |
| VM boots | Disk-image tools above plus `qemu-system-x86_64`, OVMF firmware, `systemd-boot`, and BusyBox (see [VM boot tests](boot-tests.md#common-settings) for paths, kernel requirements, and overrides) |
| Building a guest kernel | `bc` and the [native kernel build tools](build-fixtures.md#testing-a-source-built-linux-kernel) (not needed if you boot a compatible prebuilt kernel) |

For `tests/deploy-mirror.sh`, install `tuftool` once (matching the version
pinned in the [CI Dockerfile](../../ci/Dockerfile)) and keep Cargo's `bin`
directory on `PATH`:

```sh
cargo install --locked tuftool@0.17.0
```

> **Note:** `tuftool` is separate from the in-tree `tuf-fixture` example built
> directly from this checkout.

## Run the shell scenarios

The scripts in [`tests/`](../../tests) test the compiled `cps` CLI end to end
against disposable repositories, image roots, mirrors, and disks. After
building CPS, run any single script from the checkout root with
`bash tests/NAME.sh`.

> **Warning:** Every shell script creates its scratch directory with `mktemp`.
> Point `TMPDIR` at a local filesystem with enough free space (for example,
> `TMPDIR=$PWD/target/tmp`) that supports overlayfs upper directories, because
> trigger tests mount overlays inside the image.

### Binary override variables

The scenarios locate CPS and the disposable signer through these variables
(defaulting to `target/debug/cps` and `target/debug/examples/tuf-fixture`):

| Variable | Read by |
| --- | --- |
| `CPS_BIN` | `deploy-mirror.sh`, `repository-infrastructure.sh`, `hwdb-trigger.sh`, `mediators.sh`, `release-ci.sh`, `release-notes.sh`, `sharded-mirror.sh`, `systemd-actions.sh`, `triggers.sh`, and the VM tests |
| `CPS_TEST_BINARY` | The other scenarios and the fixture builders |
| `CPS_TUF_FIXTURE` | `sharded-mirror.sh` (defaults to `target/debug/examples/tuf-fixture`) |

### Run the full shell suite

Build both CPS and `tuf-fixture`, point the override variables at them (as CI
does), and run the suite:

```sh
cargo build --locked --bin cps --example tuf-fixture
export CPS_BIN="$PWD/target/debug/cps" CPS_TEST_BINARY="$PWD/target/debug/cps"
export CPS_TUF_FIXTURE="$PWD/target/debug/examples/tuf-fixture"
for test in package-identity manifest-dependencies elf-transactions elf-profile systemd-actions \
    hwdb-trigger triggers mediators package-freezes git-snapshots sources build build-outputs \
    release-ci release-notes sharded-mirror deploy-mirror repository-infrastructure boot-image \
    recipe-orchestration exit-status json-output; do
  bash "tests/$test.sh"
done
bash tests/transaction-progress.sh
```

Every scenario generates disposable keys with OpenSSL. Only
`systemd-build-worker.sh`, which needs a systemd user session, is left out of
the loop for manual runs.

> **Tip:** To run any command inside the CI container image as your own user,
> use [`ci/run.sh`](../../ci/run.sh) with `RUNNER_TEMP` set:
>
> ```sh
> RUNNER_TEMP=$PWD/target/tmp ci/run.sh -- cargo test --locked
> ```

### Scenario reference

Expand the table below for what each shell script tests and any extra host
tools it expects.

<details markdown="1">
<summary>All 24 shell scenarios and their extra dependencies</summary>

| Scenario | Covers | Also needs |
| --- | --- | --- |
| [`package-identity.sh`](../../tests/package-identity.sh) | Upstream version spelling, package IDs, and architectures | |
| [`manifest-dependencies.sh`](../../tests/manifest-dependencies.sh) | Generated library capabilities, offline dependency suggestions, and direct requirement checks | A C compiler, Python 3 |
| [`package-freezes.sh`](../../tests/package-freezes.sh) | Offline freezes, version constraints, staged unfreezing | |
| [`exit-status.sh`](../../tests/exit-status.sh) | The [exit status table](../reference/exit-status.md): usage errors, lookups that find nothing, verification and image differences, and a declined prompt | `script` from util-linux, `jq` |
| [`json-output.sh`](../../tests/json-output.sh) | The shape of the core `--json` documents against [`tests/golden/json`](../../tests/golden/json); `--update` rewrites the key lists | `jq` |
| [`mediators.sh`](../../tests/mediators.sh) | Mediated defaults, preferences, a cloned root, and reprovisioning | `jq` |
| [`transaction-progress.sh`](../../tests/transaction-progress.sh) | Plan validation, progress, read-only roots, and aborting a journaled apply | `jq` |
| [`elf-transactions.sh`](../../tests/elf-transactions.sh) | Generated requirements, transaction ELF regressions, drift, and compatible upgrades | A C compiler |
| [`elf-profile.sh`](../../tests/elf-profile.sh) | The signed ELF profile gate with a merged `/usr` and a companion publisher | A C compiler, GNU `objcopy` with `--strip-section-headers` |
| [`systemd-actions.sh`](../../tests/systemd-actions.sh) | Offline sysusers, tmpfiles, and presets on a cloned root | `systemd-sysusers`, `systemd-tmpfiles`, `systemctl`. Works under `/tmp`. |
| [`triggers.sh`](../../tests/triggers.sh) | Ordered, confined, journaled, and removable trigger outputs, and a generated initramfs | `bwrap` (as for unit tests), `ldd`, `rg`. With `kernel-install` and its `90-loaderentry.install` plugin, also checks kernel preparation. |
| [`hwdb-trigger.sh`](../../tests/hwdb-trigger.sh) | The systemd hardware database as an ordinary trigger, retry, and abort | `bwrap`, `systemd-hwdb`, `rg` |
| [`git-snapshots.sh`](../../tests/git-snapshots.sh) | Git selectors, tag versions, snapshot reservations, and concurrent preparation | `git`, `jq` |
| [`sources.sh`](../../tests/sources.sh) | HTTPS source fetching, cache races, and offline import | Python 3 |
| [`build.sh`](../../tests/build.sh) | Isolated builds, reproducibility, signed provenance, and installation | A C compiler, `make`, Python 3 |
| [`build-outputs.sh`](../../tests/build-outputs.sh) | One build with several packages, collected file lists, the unpackaged-file check, split debug information, and job counts | A C compiler, binutils, Python 3 |
| [`systemd-build-worker.sh`](../../tests/systemd-build-worker.sh) | `build.sh` inside a delegated systemd user scope with cgroup limits | A systemd user session |
| [`recipe-orchestration.sh`](../../tests/recipe-orchestration.sh) | Build order, cycle reports, pin refreshes and checks, and soname rebuild plans | A C compiler |
| [`release-ci.sh`](../../tests/release-ci.sh) | Prepare, promote, widen, deploy, and refresh with a 2-of-2 catalog threshold and test adapters | `jq`, `rg` |
| [`release-notes.sh`](../../tests/release-notes.sh) | Signed mirror release notes and publication retries with a local GitHub CLI fixture | `jq`, `rg`, `ssh-keygen`, Python 3 |
| [`sharded-mirror.sh`](../../tests/sharded-mirror.sh) | The deployment adapter with sharded targets, publication record checks, and sync | `jq`, the TUF fixture |
| [`deploy-mirror.sh`](../../tests/deploy-mirror.sh) | `cps repo deploy` and `cps repo refresh` through the release adapter: publication, refresh with only the timestamp key, an external timestamp signer, TUF root rotation and 2-of-3 revocation, publisher catalog key rotation, and descriptor trust root updates | `tuftool`, `jq`, `rg` |
| [`repository-infrastructure.sh`](../../tests/repository-infrastructure.sh) | `cps repo init`, workspace deployment with a signed mirror list, verified replicas that refuse rollback and corruption, client failover, mirror lists and ranking, and NGINX configurations | `jq` |
| [`boot-image.sh`](../../tests/boot-image.sh) | Offline Btrfs disk images: layout, registration, metadata, reproducibility, the systemd-boot version check, rejections, and failure cleanup | `btrfs-progs`, `dosfstools` (`mkfs.fat`, `fsck.fat`), `mtools`, `sfdisk`, `setfattr` |

</details>

> **Tip:** An unprivileged caller can point `CPS_DISK_TOOLS_DIR` at the absolute
> path of a directory holding trusted `btrfs-progs`, `fsck.fat`, and `mtools`
> binaries. CPS then invokes those tools instead of searching `PATH` when
> writing disk images, including during `boot-image.sh`.

For VM boot tests and signed fixture builders, continue to
[Test boot and rollback in a VM](boot-tests.md) and
[Build signed packages for tests](build-fixtures.md). Other scripts in `tests/`
(`seed-native-c.sh`, `seed-git-build.sh`, `build-toolchain.sh`, and the
`*-guest.sh` files) are internal helpers invoked by those scenarios.

## Measure performance

Two Python benchmarks emit JSON wall-clock timings. Always build release
binaries for real numbers; both scripts run under `TMPDIR` on the local
filesystem without flushing the OS page cache.

### Catalog and mirror benchmark

[`tests/benchmark-catalog.py`](../../tests/benchmark-catalog.py) generates a
reproducible distribution with dependency fan-out, `require-any`, capabilities,
and recommendations, then publishes its version history through batched
`cps publish manifests` calls. It times publishing, installing and upgrading a
dependency closure, publishing one more package into the large catalog, offline
verification, file search before and after a signed file index, and TUF export
and sync into empty and existing caches, recording peak RSS for each command.

```sh
cargo build --locked --release --bin cps --example tuf-fixture
python3 tests/benchmark-catalog.py --release --packages 30000 --versions 3 --files 40
```

Shape the generated repository with `--packages`, `--versions`, `--files`,
`--batch` (manifests per signed catalog update), `--closure`, and `--seed`.
Select alternate binaries with `--cps` and `--tuf-fixture`, keep the generated
repository with `--work DIR`, or skip TUF timings with `--skip-mirror`.

### Transaction and verification benchmark

[`tests/benchmark-apply.py`](../../tests/benchmark-apply.py) provisions a
50,000-file image by default, then times installing, removing, and reinstalling
a 10-file package, upgrading a 1000-file package, and running both full and
`--quick` verification. Pass `--cps` multiple times to compare builds on copies
of the same image:

```sh
cargo build --locked --release --bin cps
python3 tests/benchmark-apply.py --cps old/cps --cps target/release/cps
```

Tune the provisioned image with `--packages`, `--files`, and `--size`. Pass
`--repeat` to run verification multiple times (reporting the minimum), and
`--work DIR` to keep the repository and image for reuse.
