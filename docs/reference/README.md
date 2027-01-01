# CLI reference

[Documentation](../README.md) · [Quickstart](../quickstart.md) ·
[Concepts](../concepts.md)

Use `cps --help` to list commands by task and `cps COMMAND --help` (including
nested paths like `cps repo sync --help`) for exact syntax and options.

Shared conventions across commands:

- Without `--root`, image commands act on the running system configured by
  `--config` (`/etc/cps/image.kdl`); pass `--root IMAGE` for an inactive image.
- Mutating commands accept `-y` (skip confirmation), `-n` (dry run),
  `--save-plan PLAN` (for `cps fetch` / `cps apply`), and `--stage` (trial boot
  on the running system). `install` and `upgrade` accept `--no-refresh`.
- Query and status commands accept `--json` (see [JSON output](json.md)).
- Signing commands take `--key`; output paths take `-o`/`--output`.
- Every command uses the [exit status table](exit-status.md): `0` success, `1`
  error, `2` usage, `3` check found something, `4` prompt declined.

## Man pages

`cps(1)` lists all commands, and each top-level `cps-COMMAND(1)` page includes a
**Subcommand reference** covering nested subcommands. Browse them directly in
this site or read the roff files from a checkout:

```sh
man -l docs/reference/man/cps.1
man -l docs/reference/man/cps-install.1
```

To install the man pages for your user account:

```sh
man_dir="${XDG_DATA_HOME:-$HOME/.local/share}/man"
install -d "$man_dir/man1"
install -m 0644 docs/reference/man/*.1 "$man_dir/man1/"
man -M "$man_dir" cps
```

## Commands by task

| Task | Commands | Guide |
| --- | --- | --- |
| Install and upgrade a running system | [install](man/cps-install.1), [upgrade](man/cps-upgrade.1) (`upgrade --check`), [remove](man/cps-remove.1), [autoremove](man/cps-autoremove.1) | [Running system](../client/system.md) |
| Recover a change | [repair](man/cps-repair.1), [revert](man/cps-revert.1), [status](man/cps-status.1), [resume](man/cps-resume.1), [abort](man/cps-abort.1), [history](man/cps-history.1) | [Recover an interrupted change](../client/system.md#recover-an-interrupted-change) · [Abort a transaction](../client/images.md#abort-a-transaction) |
| Find packages and inspect their dependencies | [list](man/cps-list.1), [search](man/cps-search.1), [info](man/cps-info.1), [policy](man/cps-policy.1), [owner](man/cps-owner.1), [contents](man/cps-contents.1), [deps](man/cps-deps.1), [rdeps](man/cps-rdeps.1), [why](man/cps-why.1) | [Package queries](../client/queries.md) |
| Change package preferences and review configuration proposals | [freeze](man/cps-freeze.1), [unfreeze](man/cps-unfreeze.1), [mark](man/cps-mark.1), [facet](man/cps-facet.1), [mediator](man/cps-mediator.1), [config](man/cps-config.1) | [Image configuration](../client/configuration.md) |
| Initialize, adopt, compare, lock, or write images | [image](man/cps-image.1) (`image create`, `image adopt`, `image diff`, `image lock`, `image disk`) | [Profiles and image locks](../client/profiles.md) · [Offline disk images](../setups/disk-image.md) |
| Merge local `/etc` changes into a newer factory `/etc` | [etc](man/cps-etc.1) (`etc merge`) | [Merge /etc trees yourself](../client/images.md#merge-etc-trees-yourself) |
| Save, review, and apply a plan, or verify an image | [fetch](man/cps-fetch.1), [apply](man/cps-apply.1), [verify](man/cps-verify.1) | [Inactive images](../client/images.md) |
| Restore split debug symbols for static archives and objects | [debug](man/cps-debug.1) (`debug restore`) | [Restoring debug symbols](../client/configuration.md#restoring-debug-symbols-for-static-archives) · [Stripping and debug information](../maintainer/builds.md#stripping-and-debug-information) |
| Configure trust | [publisher](man/cps-publisher.1) | [Trusted publishers](../client/publishers.md) |
| Prepare and build packages | [manifest](man/cps-manifest.1), [source](man/cps-source.1), [build](man/cps-build.1), [develop](man/cps-develop.1) | [Package maintainers](../maintainer/README.md) |
| Check a published package against its recipe, or build and install an edited one | [rebuild](man/cps-rebuild.1) | [Rebuild or customize a package](../client/system.md#rebuild-or-customize-a-package) |
| Order recipe builds, plan rebuilds, and refresh recipe pins | [recipe](man/cps-recipe.1) (`recipe order`, `recipe show`, `recipe compare-versions`, `recipe rebuilds`, `recipe repin`, `recipe fetch-toolchain`) | [Plan builds across recipes](../maintainer/orchestration.md) |
| Publish packages and manage the publisher trust root | [publish](man/cps-publish.1) (`publish manifests`, `publish bundle`, `publish release`), [repo](man/cps-repo.1) (`repo trust`, `repo resign`, `repo withdraw`) | [Publish and retire packages](../publisher/publishing.md) |
| Archive build evidence, verify rebuilds, and track reproducibility | [repo](man/cps-repo.1) (`repo attestation`, `repo rebuild-inputs`, `repo verify-rebuild`, `repo reproducibility`, `repo archive-sources`), [source](man/cps-source.1) (`source fetch-archived`) | [Archive and verify build evidence](../publisher/rebuilds.md) |
| Set up and serve a repository, its replicas, and LAN caches | [repo](man/cps-repo.1) (`repo init`, `repo deploy`, `repo refresh`, `repo replicate`, `repo nginx-config`) | [Quick setup](../publisher/mirrors.md#quick-setup) |
| Serve debug symbols to debuggers by build ID | [repo](man/cps-repo.1) (`repo debuginfod`) | [Serve debug symbols over debuginfod](../publisher/debuginfod.md) |
| Export, sign, sync, or refresh a mirror by hand | [repo](man/cps-repo.1) (`repo export`, `repo sign-export`, `repo refresh-metadata`, `repo sync`) | [Serve a mirror](../publisher/mirrors.md) · [Mirror clients](../client/mirrors.md) |
| Choose and rank the mirrors a client uses | [publisher](man/cps-publisher.1) (`publisher mirror list`, `publisher mirror rank`) | [Mirror lists](../client/publishers.md#mirror-lists) |
| Create, name, inspect, or switch boot environments | [boot](man/cps-boot.1) | [Boot operations](../setups/boot-operations.md) |
| Apply and inspect kernel livepatches | [kernel](man/cps-kernel.1) | [Apply a livepatch](../client/system.md#apply-a-livepatch) |

## Configuration and data formats

All KDL files are KDL 2.0 starting with `schema-version 1 kind="KIND"` (names
are spelled out, SHA-256 digests end in `-sha256`, retention settings start with
`keep-`, and trust roots use `trust-root`). For exact signed/persisted byte
layouts and golden fixtures, see [Format specifications](formats.md).

| File | Where to start |
| --- | --- |
| KDL `package-manifest` | [Actions, dependency declarations, and versions](../maintainer/manifests.md), and the [canonical text CPS signs](formats.md#canonical-manifest-text) |
| Signed publisher catalog root and shards in JSON, version 1 | [Signed catalog format](../publisher/publishing.md#signed-catalog-format) |
| Publisher trust root in JSON, version 1 | [Publisher trust root](../publisher/publishing.md#publisher-trust-root) |
| KDL `build-recipe`, `toolchain-config`, and `build-worker` | [Pinned toolchains, sources, and worker settings](../maintainer/builds.md) |
| KDL `image-config` | [Publisher blocks](../client/publishers.md), [mirror definitions](../client/mirrors.md#synchronizing-a-signed-profile), and [Btrfs system settings](../setups/btrfs.md#configure-live-system-commands) |
| KDL `build-trust` | [Verifying builds on images and workers](../publisher/rebuilds.md#verifying-builds-on-images-and-workers) |
| KDL `publish-policy` and `publish-release` | [Publishing policy](../publisher/publishing.md#publishing-policy) and [coordinated releases](../publisher/publishing.md#publish-a-coordinated-release) |
| KDL `signer` | [External signer protocol](../publisher/mirrors.md#external-signer-protocol) |
| KDL `mirror-list` | [Local mirror lists](../client/publishers.md#mirror-lists) and [signed public mirror lists](../publisher/mirrors.md#publish-a-mirror-list) |
| Publication record `.tuf-publication.json`, format 1 | [Deploying and refreshing](../publisher/mirrors.md#deploying-and-refreshing) |
| Image state in SQLite, version 1 | [Verify an image and locate its state](../client/images.md#verify-an-image-and-locate-its-state) |
| Saved plan in JSON, version 1 | [Save, review, and apply a plan](../client/images.md#save-review-and-apply-a-plan) |
| Transaction history in JSON | [Inspect transaction history](../client/images.md#inspect-transaction-history) |
| Build provenance predicate, version 1 | [Building and publishing with signed evidence](../maintainer/builds.md#building-and-publishing-with-signed-evidence) |
| Payload delta, version 1 | [Sharded targets and delta payloads](../publisher/mirrors.md#sharded-targets-and-delta-payloads) |
| Image lock in JSON, version 1 | [Reproduce a package composition](../client/profiles.md#provisioning-the-same-composition-on-another-machine) |
| CPS boot entry metadata, version 1 | [Inspect and roll back boot environments](../setups/boot-operations.md) |
| Publisher bootstrap descriptor in JSON, version 1 | [Deploying and refreshing](../publisher/mirrors.md#deploying-and-refreshing) |

## Regenerate the man pages

[`generate-man.py`](generate-man.py) generates `docs/reference/man/*.1` and
updates the `doc.man` file list in [`packaging/cps.kdl`](../../packaging/cps.kdl)
from the built binary's `--help` output. Edit CLI help in `src/cli.rs`, never
the generated `.1` files:

```sh
cargo build --locked --bin cps
python3 docs/reference/generate-man.py --cps target/debug/cps
python3 docs/reference/generate-man.py --cps target/debug/cps --check
```

CI runs `--check` after building CPS; commit regenerated pages and any
`packaging/cps.kdl` changes alongside CLI help edits.
