# Features

[Documentation](README.md) · [Quickstart](quickstart.md) ·
[Concepts](concepts.md) · [CLI reference](reference/README.md)

Everything CPS can do at a glance, organized by workflow. Click any feature to
jump straight to its guide.

## On this page

- [Installing and managing software](#installing-and-managing-software)
- [Safe transactions and recovery](#safe-transactions-and-recovery)
- [Boot environments, kernels, and disk images](#boot-environments-kernels-and-disk-images)
- [Customizing and reproducing images](#customizing-and-reproducing-images)
- [Packaging and reproducible builds](#packaging-and-reproducible-builds)
- [Signing, mirrors, and release operations](#signing-mirrors-and-release-operations)
- [Scripting, reference, and testing](#scripting-reference-and-testing)

## Installing and managing software

Day-to-day tools for finding packages, keeping systems current, and inspecting
what is installed.

- [Install, upgrade, and remove](client/system.md#search-install-and-upgrade) — Solve dependencies, preview every change before touching disk, and clean up unused packages.
- [Update checks and held-package diagnostics](client/system.md#check-updates-and-diagnose-held-packages) — Check for updates without changing the system and see exactly why a package is held back.
- [Live-only and unattended upgrades](client/system.md#live-only-and-unattended-upgrades) — Configure per-host unattended policies (mode, exclusions, advisory gating, autoremove, AC guard, scheduled reboot/handover) and replaceable auto-staged trials.
- [Search by name or file path](client/queries.md#find-which-package-ships-a-file) — Find which package ships a command or file across trusted catalogs, even with index-only caches.
- [Offline inspection and dependency tracing](client/queries.md#ownership-contents-and-dependencies) — Query file ownership, package contents, reverse dependencies, and why a package is installed.
- [Build dependencies and dev shells](client/system.md#install-a-packages-build-dependencies) — Install a package's build requirements or open an interactive sandboxed recipe shell.

## Safe transactions and recovery

Every change to a running machine or offline root is planned, verified, and
journaled so nothing is left half-applied.

- [Recoverable journaled transactions](client/system.md#recover-an-interrupted-change) — Resume an interrupted update where it stopped or undo it cleanly without leaving broken state.
- [Saved plans and offline staging](client/images.md#save-review-and-apply-a-plan) — Review a saved plan, fetch payloads ahead of time, and apply it when ready.
- [Offline verification and repair](client/images.md#verify-an-image-and-locate-its-state) — Verify every managed file against its signed manifest and restore damaged files or vendor defaults.
- [SELinux labels](client/images.md#selinux-labels) — Label every written path from the image's own SELinux policy, whether or not the kernel enforces it.
- [Inactive images and rootless adoption](client/images.md) — Manage offline directory roots, diff two images, and adopt rootless roots when moving to real privileges.

## Boot environments, kernels, and disk images

Btrfs snapshots and UEFI boot integration let you update kernels and core
system libraries with automatic fallback.

- [Backups, trial boots, and automatic rollback](client/system.md#stage-changes-for-the-next-boot) — Back up the root before live updates, and stage kernel or core changes into a trial snapshot that rolls back if health checks fail.
- [Shared /var and shutdown /etc merges](setups/btrfs.md#share-var-between-boot-environments) — Keep logs and databases across rollbacks and carry local `/etc` edits into a staged trial on reboot.
- [Boot environment management](setups/boot-operations.md) — List, name, diff, activate, capture, roll back, and automatically prune old roots.
- [systemd-boot, signed UKIs, and direct UEFI](setups/btrfs.md#activating-btrfs-roots) — Boot split kernel entries, Secure Boot-signed Unified Kernel Images, or firmware-direct UEFI entries.
- [Kernel livepatches and handover](client/system.md#apply-a-livepatch) — Apply kernel livepatches without rebooting or hand over directly to a staged kernel.
- [Offline bootable disk images](setups/disk-image.md) — Write reproducible GPT Btrfs disk images for VMs and installers without root or loop devices.

## Customizing and reproducing images

Tailor what lands on disk without forking packages, and replicate tested setups
across machines.

- [Package version freezes](client/configuration.md#freezing-package-versions) — Hold individual packages at an exact version across system upgrades.
- [Facets and split debug symbols](client/configuration.md#facets-on-an-existing-image) — Toggle optional files like man pages, locales, headers, or debug symbols.
- [Preserved configuration review](client/configuration.md#reviewing-configuration-updates) — Keep your `/etc` edits during upgrades and diff or merge staged vendor updates at your own pace.
- [Mediated symlinks](client/configuration.md#choose-the-provider-of-a-mediated-link) — Pick which installed provider supplies a shared path such as `/usr/bin/editor`.
- [Package rebuilds](client/system.md#rebuild-or-customize-a-package) — Check an installed package against its published recipe, or edit the recipe and install your own build with one command.
- [Signed release profiles and phased rollouts](client/profiles.md) — Follow a pre-tested distribution base with gradual rollouts and advisories while keeping local packages.
- [Image locks and air-gapped bundles](client/profiles.md#provisioning-the-same-composition-on-another-machine) — Lock an exact image composition and export self-contained verified bundles for offline installs.
- [SBOM and CSAF VEX export](client/images.md#export-an-sbom) — Export deterministic CycloneDX 1.6 or SPDX 2.3 SBOMs from images, locks, or catalogs, and CSAF 2.0 VEX advisories from signed release profiles.

## Packaging and reproducible builds

Declarative manifests and offline sandboxes replace ad-hoc build environments
and root install scripts.

- [Declarative KDL manifests](maintainer/manifests.md) — Declare files, permissions, capabilities, and rich dependencies without pre- or post-install scripts.
- [Automatic ELF library dependencies](maintainer/manifests.md#generated-shared-library-dependencies) — Derive shared-library requirements and capabilities automatically from compiled binaries.
- [Systemd and kernel declarations](maintainer/systemd.md) — Provision users, `/var` paths, unit presets, and kernel artifacts declaratively.
- [Sandboxed triggers](maintainer/triggers.md) — Rebuild shared caches, hardware databases, and initramfs images once per transaction inside Bubblewrap, or on demand with `cps trigger run` after a local `/etc` change.
- [Offline sandboxed builds](maintainer/builds.md) — Compile from digest-pinned sources and toolchains with multi-package recipes on scratch space the host sizes.
- [Multi-recipe build planning](maintainer/orchestration.md) — Compute build order, plan soname rebuilds, and refresh source hashes across a recipe tree.

## Signing, mirrors, and release operations

Layered cryptography separates package signing, build verification, and mirror
transport.

- [Signed catalogs and threshold trust roots](publisher/publishing.md) — Publish sharded ML-DSA-65 catalogs under offline root keys with automatic client rotation and recovery.
- [HSM, PKCS#11, and KMS signers](publisher/mirrors.md#external-signer-protocol) — Keep publisher and mirror signing keys off disk behind a pluggable external signer protocol.
- [Build attestations and independent rebuilds](publisher/rebuilds.md) — Archive build inputs, verify worker-signed attestations, track reproducibility asynchronously, and enforce client build trust.
- [TUF mirrors, deltas, replicas, and LAN caches](publisher/mirrors.md) — Serve signed HTTPS origins with payload deltas, full replicas, and NGINX read-through caches.
- [Debug symbols over debuginfod](publisher/debuginfod.md) — Export a static debuginfod tree so debuggers fetch symbols by build ID from your HTTPS host.
- [Multi-publisher priority and mirror ranking](client/publishers.md) — Order multiple publishers, rank mirrors by latency, sync index-only caches, and handle mirror outages gracefully.
- [Release tracks](publisher/tracks.md) — Keep supported releases beside a rolling track under one publisher, branched without rebuilds and switched with an explicit step.
- [Release validation](publisher/profiles.md#checking-release-composition) — Validate full-image compositions, upgrade paths, and ELF linkage before promoting a release.

## Scripting, reference, and testing

Stable interfaces for automation and end-to-end verification for contributors.

- [JSON output for scripts](reference/json.md) — Inspect packages, update checks, diffs, and boot state with documented machine-readable JSON.
- [Stable exit statuses](reference/exit-status.md) — Distinguish actionable check findings (exit status 3) from errors and declined prompts.
- [Man pages and format specs](reference/README.md) — Complete section-1 CLI manual pages plus exact byte-level format specifications.
- [QEMU UEFI and Btrfs boot tests](developer/boot-tests.md) — Run automated unit, shell, and VM boot tests built from real-software fixtures.
