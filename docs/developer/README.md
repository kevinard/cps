# Develop CPS

[Documentation](../README.md) · [Concepts](../concepts.md) ·
[CLI reference](../reference/README.md)

Build CPS from a fresh checkout, find your way around the codebase, and run the
lints, tests, and benchmarks. For QEMU boot tests and signed package fixtures,
see [Test boot and rollback in a VM](boot-tests.md) and
[Build signed packages for tests](build-fixtures.md). For design
notes, see [Boot measurements across upgrades](boot-measurements.md) and
[A verified read-only /usr](verified-usr.md).

## On this page

- [Build CPS](#build-cps)
- [Build the HTML manual](#build-the-html-manual)
- [Code layout](#code-layout)
- [Internal records](#internal-records)
- [Run the unit tests](#run-the-unit-tests)
  - [Optional host tools for unit tests](#optional-host-tools-for-unit-tests)
- [Run the shell scenarios](#run-the-shell-scenarios)
- [Fuzz the parsers](#fuzz-the-parsers)
- [Measure performance](#measure-performance)

## Build CPS

CPS builds on Linux with `/proc` mounted and kernel support for `openat2`. You
need Rust 1.99 or later ([`rust-toolchain.toml`](../../rust-toolchain.toml)
selects the pinned CI toolchain, Clippy, and `rustfmt` automatically under
`rustup`), a C linker, `pkg-config`, and development libraries for SQLite and
`libseccomp`. For the pinned CI image, see the
[CI Dockerfile](../../ci/Dockerfile) and
[Rust archive hashes](../../ci/rust-dist.sha256).

From the checkout root, build the debug binary, release binary, or disposable
TUF signer (`tuf-fixture`) used by mirror and VM tests:

```sh
cargo build --locked --bin cps
target/debug/cps --version

cargo build --locked --release --bin cps
cargo build --locked --example tuf-fixture
```

> **Note:** Release binaries do not come from CI; CPS builds and signs itself
> from [`packaging/cps-build.kdl.in`](../../packaging/cps-build.kdl.in). See
> [Building CPS itself](build-fixtures.md#building-cps-itself) to run that
> workflow.

## Build the HTML manual

With Python 3.11 or newer, build the static manual from the checkout root and
serve it locally:

```sh
python3 -m venv target/docs-venv
target/docs-venv/bin/python -m pip install -r docs/website/requirements.txt
target/docs-venv/bin/python docs/website/build.py
python3 -m http.server --bind 127.0.0.1 --directory target/docs 8000
```

`build.py` validates local links and anchors, renders section 1 man pages into
HTML, and removes stale files in the output directory (`--output DIR`,
`--repository URL`, `--branch NAME`). After changing CLI arguments or help
text, [regenerate the man pages](../reference/README.md#regenerate-the-man-pages)
so the HTML manual stays in sync.

## Code layout

[`src/main.rs`](../../src/main.rs) delegates straight to
[`src/cli.rs`](../../src/cli.rs). The crate builds as a library for tests, but
nothing is a public API: internal items are `pub(crate)` and test-only helpers
sit behind `cfg(test)` so dead-code checks stay strict. The one exception is
`cps::fuzz`, which exists only under `--cfg fuzzing` for the fuzz targets.

- **Command groups and shared CLI arguments and output** [`src/cli/`](../../src/cli)
- **Core types and KDL:** [`src/model.rs`](../../src/model.rs), [`src/kdl_format.rs`](../../src/kdl_format.rs), [`src/generate.rs`](../../src/generate.rs)
- **Planning, applying, and verifying:** [`src/plan/`](../../src/plan), [`src/apply.rs`](../../src/apply.rs), [`src/triggers.rs`](../../src/triggers.rs), [`src/verify.rs`](../../src/verify.rs), [`src/image/`](../../src/image)
- **Repositories, mirrors, and signing:** [`src/repo.rs`](../../src/repo.rs), [`src/repo/`](../../src/repo)
- **Builds and provenance:** [`src/build/`](../../src/build), [`src/orchestrate.rs`](../../src/orchestrate.rs), [`src/attestation.rs`](../../src/attestation.rs)
- **Boot environments and kernel updates:** [`src/boot/`](../../src/boot), [`src/kernel/`](../../src/kernel)
- **Tests:** unit tests live beside each module, with cross-module suites in [`src/tests.rs`](../../src/tests.rs) and [`src/tests/`](../../src/tests). Shared fixtures, such as the scratch publisher `Fixture`, live in [`src/test_support/`](../../src/test_support)

<details markdown="1">
<summary>Full module map</summary>

| Area | Modules |
| --- | --- |
| Package model, versions, facets, metadata, recorded digests | [`src/model.rs`](../../src/model.rs), [`src/model/`](../../src/model) |
| KDL documents (manifests, recipes, configs, policies, trust) | [`src/kdl_format.rs`](../../src/kdl_format.rs), [`src/kdl_format/`](../../src/kdl_format) |
| Manifest generation, dependency review, ELF capabilities | [`src/generate.rs`](../../src/generate.rs), [`src/generate/`](../../src/generate) |
| Plans, SAT dependency resolver, freezes, renames, ordering | [`src/plan/`](../../src/plan) (`resolve/sat.rs`, `order.rs`) |
| Transaction apply/resume/abort and ELF regression check | [`src/apply.rs`](../../src/apply.rs), [`src/apply/elf.rs`](../../src/apply/elf.rs) |
| Trigger planning, Bubblewrap handlers, overlays | [`src/triggers.rs`](../../src/triggers.rs) |
| Installed-state verification (`verify`, `verify --quick`) | [`src/verify.rs`](../../src/verify.rs) |
| Image state, path exchanges, locks, history, queries | [`src/image/`](../../src/image), [`src/query.rs`](../../src/query.rs) |
| Live system commands, systemd integration, mount boundaries | [`src/system.rs`](../../src/system.rs), [`src/systemd.rs`](../../src/systemd.rs), [`src/systemd/`](../../src/systemd), [`src/mountinfo.rs`](../../src/mountinfo.rs) |
| Catalog model, verification, shards, signing keys, trust | [`src/repo.rs`](../../src/repo.rs), [`src/repo/catalog.rs`](../../src/repo/catalog.rs), [`src/repo/shards.rs`](../../src/repo/shards.rs), [`src/repo/keys.rs`](../../src/repo/keys.rs) |
| Publication, profiles, rebuild inputs, source archives, Git snapshots | [`src/repo/publish.rs`](../../src/repo/publish.rs), [`src/repo/publish/`](../../src/repo/publish) |
| Build attestations and catalog admission | [`src/attestation.rs`](../../src/attestation.rs), [`src/repo/evidence.rs`](../../src/repo/evidence.rs) |
| Mirror clients, bootstrap, sync, cache, failover | [`src/repo/release/client.rs`](../../src/repo/release/client.rs), [`src/repo/release/client/`](../../src/repo/release/client) |
| Mirror servers, export, signing, deployment, replicas | [`src/repo/release/server.rs`](../../src/repo/release/server.rs), [`src/repo/release/server/`](../../src/repo/release/server) |
| Pinned builds, sandboxing, debug info, orchestration | [`src/build/`](../../src/build), [`src/debug.rs`](../../src/debug.rs), [`src/orchestrate.rs`](../../src/orchestrate.rs) |
| Boot environments, Btrfs images, `systemd-boot`, UEFI, UKIs | [`src/boot/`](../../src/boot), [`src/boot/systemd_boot.rs`](../../src/boot/systemd_boot.rs) |
| Kernel livepatches and Kexec Handover (KHO/LUO) | [`src/kernel/`](../../src/kernel) |
| Bounded HTTPS transport and file capabilities | [`src/transport.rs`](../../src/transport.rs), [`src/file_caps.rs`](../../src/file_caps.rs) |

</details>

## Internal records

Every on-disk record carries an explicit format version or header marker (see
[Format specifications](../reference/formats.md#efi-system-partition-state) and
[`src/tests/records.rs`](../../src/tests/records.rs)) so newer binaries
diagnose incompatible state cleanly instead of failing mid-decode.

> **Warning:** [`src/tests/records.rs`](../../src/tests/records.rs) pins the
> JSON shapes of saved plans, journals, image state rows, transaction details,
> and every fixture under [`tests/golden/records`](../../tests/golden/records).
> Any incompatible change requires bumping the record format version, keeping
> older records readable, and updating goldens with `CPS_UPDATE_GOLDEN=1`.

## Run the unit tests

Use a local scratch directory under `target/tmp` and run the suite (or filter
to a module/test such as `cargo test --locked tests::transitions`):

```sh
mkdir -p target/tmp
TMPDIR=$PWD/target/tmp cargo test --locked
```

Before running `cargo test --frozen --all-targets`, CI requires all four checks
below to pass without warnings:

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
RUSTDOCFLAGS='-D warnings' cargo doc --locked --no-deps
python3 ci/check-dependencies.py
```

[`check-dependencies.py`](../../ci/check-dependencies.py) keeps the build on a
single crypto backend (`aws-lc-rs`, rejecting `ring`) and flags duplicate crate
versions missing from [`duplicate-crates.txt`](../../ci/duplicate-crates.txt)
(accept reviewed duplicates with `--update`). Crash-recovery tests re-exec the
test binary with test-only `CPS_TEST_*` worker variables set automatically.

### Optional host tools for unit tests

Unit tests need no root privileges. Installing these tools enables additional
tests that otherwise skip:

| Tool | Tests exercised |
| --- | --- |
| `/usr/bin/bwrap` | Trigger handlers in `src/tests/triggers.rs` (needs unprivileged user namespaces and `--overlay-src`) |
| `openssl`, `ssh-keygen` | External signer tests |
| `sfdisk` | GPT reader tests with 512-byte and 4096-byte sectors |
| `git`, `ldd` | Git snapshot and trigger fixtures |

> **Note:** On hosts that restrict unprivileged user namespaces (such as Ubuntu
> with AppArmor), `bwrap` fails unless you run
> `sysctl -w kernel.apparmor_restrict_unprivileged_userns=0` or install an
> AppArmor profile for `bwrap` like the one in CI.

## Run the shell scenarios

Scripts in [`tests/`](../../tests) exercise the compiled `cps` CLI end to end
with disposable OpenSSL keys. Install host dependencies once via your package
manager:

- **Offline disk images (`boot-image.sh`):** `btrfs-progs`, `dosfstools`,
  `mtools`, `util-linux` (`sfdisk`), `attr` (`setfattr`, `getfattr`), `openssl`
- **VM boots:** disk-image tools plus `qemu-system-x86_64`, OVMF,
  `systemd-boot`, and BusyBox (see
  [Common settings](boot-tests.md#common-settings))
- **Mirror deployment (`deploy-mirror.sh`):** install `tuftool` matching
  [`ci/Dockerfile`](../../ci/Dockerfile) (separate from in-tree `tuf-fixture`):
  `cargo install --locked tuftool@0.17.0`

> **Warning:** Point `TMPDIR` at a local filesystem with free space that
> supports overlayfs upper directories (for example, `TMPDIR=$PWD/target/tmp`),
> because trigger scenarios mount overlays inside the image.

Scenarios default to `target/debug/cps` and `target/debug/examples/tuf-fixture`,
overridable via `CPS_BIN` (mirror, trigger, mediator, systemd, and VM
scripts), `CPS_TEST_BINARY` (the remaining scenarios and fixture builders), and
`CPS_TUF_FIXTURE` (`sharded-mirror.sh`). Run one script with
`bash tests/NAME.sh`, or run the full CI shell suite:

```sh
cargo build --locked --bin cps --example tuf-fixture
export CPS_BIN="$PWD/target/debug/cps" CPS_TEST_BINARY="$PWD/target/debug/cps"
export CPS_TUF_FIXTURE="$PWD/target/debug/examples/tuf-fixture"
for test in package-identity manifest-dependencies elf-transactions elf-profile systemd-actions \
    hwdb-trigger triggers mediators package-freezes git-snapshots sources build build-outputs \
    sharded-mirror deploy-mirror repository-infrastructure boot-image \
    recipe-orchestration rebuild exit-status json-output; do
  bash "tests/$test.sh"
done
bash tests/transaction-progress.sh
```

Other scripts in `tests/` (`seed-*.sh`, `build-toolchain.sh`, `*-guest.sh`)
are internal helpers.

> **Tip:** Run any command inside the CI container image as your own user with
> `RUNNER_TEMP=$PWD/target/tmp ci/run.sh -- cargo test --locked`. For
> unprivileged disk-image runs, point `CPS_DISK_TOOLS_DIR` at an absolute
> directory holding trusted `btrfs-progs`, `fsck.fat`, and `mtools` binaries so
> CPS invokes them instead of searching `PATH`.

<details markdown="1">
<summary>All 22 shell scenarios and extra host dependencies</summary>

| Scenario | Covers | Also needs |
| --- | --- | --- |
| [`package-identity.sh`](../../tests/package-identity.sh) | Upstream versions, package IDs, and architectures | |
| [`manifest-dependencies.sh`](../../tests/manifest-dependencies.sh) | Generated library capabilities and dependency review | C compiler, Python 3 |
| [`package-freezes.sh`](../../tests/package-freezes.sh) | Offline freezes, version constraints, staged unfreezing | |
| [`exit-status.sh`](../../tests/exit-status.sh) | [Exit status codes](../reference/exit-status.md) and declined prompts | `script`, `jq` |
| [`json-output.sh`](../../tests/json-output.sh) | `--json` shapes against [`tests/golden/json`](../../tests/golden/json) (`--update` refreshes) | `jq` |
| [`mediators.sh`](../../tests/mediators.sh) | Mediated defaults, preferences, cloned roots, reprovisioning | `jq` |
| [`transaction-progress.sh`](../../tests/transaction-progress.sh) | Plan validation, progress, read-only roots, aborting applies | `jq` |
| [`elf-transactions.sh`](../../tests/elf-transactions.sh) | Generated ELF requirements, regressions, drift, upgrades | C compiler |
| [`elf-profile.sh`](../../tests/elf-profile.sh) | Signed ELF profile gate, merged `/usr`, companion publisher | C compiler, GNU `objcopy` (`--strip-section-headers`) |
| [`systemd-actions.sh`](../../tests/systemd-actions.sh) | Offline sysusers, tmpfiles, and presets on a cloned root | `systemd-sysusers`, `systemd-tmpfiles`, `systemctl` |
| [`triggers.sh`](../../tests/triggers.sh) | Confined, journaled, removable trigger outputs and initramfs | `bwrap`, `ldd`, `rg` (optional: `kernel-install`) |
| [`hwdb-trigger.sh`](../../tests/hwdb-trigger.sh) | Systemd hwdb trigger, retry, and abort | `bwrap`, `systemd-hwdb`, `rg` |
| [`git-snapshots.sh`](../../tests/git-snapshots.sh) | Git selectors, tag versions, snapshot reservations | `git`, `jq` |
| [`sources.sh`](../../tests/sources.sh) | HTTPS source fetching, cache races, offline import | Python 3 |
| [`build.sh`](../../tests/build.sh) | Isolated builds, reproducibility, signed provenance | C compiler, `make`, Python 3 |
| [`build-outputs.sh`](../../tests/build-outputs.sh) | Multi-package builds, collected file lists, split debug info | C compiler, binutils, Python 3 |
| [`rebuild.sh`](../../tests/rebuild.sh) | `cps rebuild` from mirrors: matching and differing packages, retained toolchains, edited recipes | `openssl` |
| [`recipe-orchestration.sh`](../../tests/recipe-orchestration.sh) | Build order, cycles, pin refreshes, soname rebuild plans | C compiler |
| [`sharded-mirror.sh`](../../tests/sharded-mirror.sh) | Sharded deployment, publication checks, sync | `jq`, `tuf-fixture` |
| [`deploy-mirror.sh`](../../tests/deploy-mirror.sh) | Deploy, refresh, external signers, TUF and key rotation | `tuftool`, `jq`, `rg` |
| [`repository-infrastructure.sh`](../../tests/repository-infrastructure.sh) | `repo init`, replicas, failover, mirror lists, NGINX configs | `jq` |
| [`boot-image.sh`](../../tests/boot-image.sh) | Offline Btrfs disk images, reproducibility, cleanup | `btrfs-progs`, `dosfstools`, `mtools`, `sfdisk`, `setfattr` |

</details>

## Fuzz the parsers

[`fuzz/`](../../fuzz) holds [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz)
targets for the parsers that read untrusted bytes:

| Target | Input |
| --- | --- |
| `delta` | A binary delta, applied to a fixed base file |
| `manifest` | KDL package manifest text |
| `gpt` | The first 34 sectors of a disk's GPT |
| `catalog_root` | A signed catalog root envelope |
| `catalog_shard` | A catalog shard |

Each target calls an entry point beside its parser that panics only when the
parser breaks one of its own invariants, such as a delta writing past its
declared size or a parsed manifest not reading back the same. The fuzzer
reports any other panic, a hang, or excessive memory use as a crash.

Install cargo-fuzz once (`cargo install --locked cargo-fuzz`). It builds with
the pinned toolchain when the address sanitizer is off (`-s none`); the
parsers are safe Rust, so the sanitizer adds little. Run one target until
stopped, or for a fixed time:

```sh
cargo fuzz run -s none --target-dir target delta \
    fuzz/corpus/delta fuzz/seeds/delta -- -max_total_time=600
```

The first directory collects inputs that reach new code and is ignored by
Git. [`fuzz/seeds`](../../fuzz/seeds) holds valid starting inputs for each
target. The unit tests check that every seed still parses and run a few
hundred mutations of each through the same entry point, so the targets stay
working under `cargo test`. After a format change, regenerate the seeds with
`CPS_UPDATE_GOLDEN=1 cargo test --locked fuzz_seeds`.

A crash is saved under `fuzz/artifacts/TARGET/`. Replay it with
`cargo fuzz run -s none --target-dir target TARGET fuzz/artifacts/TARGET/FILE`,
fix the parser, and add the input as a unit test.

## Measure performance

Three Python scripts emit JSON timings under `TMPDIR` (always build
`--release` for real numbers):

- **Catalog and mirror ([`tests/benchmark-catalog.py`](../../tests/benchmark-catalog.py)):** times publishing, install/upgrade, verification, file search, and TUF export/sync with peak RSS (`--packages`, `--versions`, `--files`, `--batch`, `--closure`, `--seed`, `--skip-mirror`, `--work DIR`).
- **Transactions and verify ([`tests/benchmark-apply.py`](../../tests/benchmark-apply.py)):** provisions a 50,000-file image and times install, remove, upgrade, and full/`--quick` verify; repeat `--cps` to compare builds (`--packages`, `--files`, `--size`, `--repeat`, `--work DIR`).
- **Release and fetch ([`tests/benchmark-mirror.py`](../../tests/benchmark-mirror.py)):** publishes distinct files with a distribution's size spread, then times first, unchanged, and one-package deployments, refresh, repository verification, replication, and syncing and installing over HTTPS with added latency. Reports wall and CPU time, peak RSS, and storage I/O; repeat `--cps` to compare builds (`--packages`, `--files`, `--latency-ms`, `--mbit`, `--seed`, `--work DIR`). `--repository DIR --publisher NAME --install PACKAGE` measures a copy of an existing repository instead, with throwaway TUF keys; run that under `unshare --map-auto --map-root-user` to include applying the install. Use a disk, since tmpfs hides the cost of flushing.
- **End-to-end suite ([`tests/benchmark-suite.py`](../../tests/benchmark-suite.py)):** measures all 27 core operations (publish, deploy, refresh, verify-repo, replicate, sync, plan, fetch, apply, verify, queries, incremental upgrade) with wall/CPU time, peak RSS, disk I/O, HTTP request/byte counts, and on-disk footprints; repeat `--cps` to compare builds.

```sh
cargo build --locked --release --bin cps --example tuf-fixture --example mirror-server
python3 tests/benchmark-catalog.py --release --packages 30000 --versions 3 --files 40
python3 tests/benchmark-apply.py --cps old/cps --cps target/release/cps
TMPDIR=~/.cache python3 tests/benchmark-mirror.py --cps old/cps --cps target/release/cps
python3 tests/benchmark-suite.py --cps old/cps --cps target/release/cps --work .bench/suite
```
