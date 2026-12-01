# CLI reference

[Documentation](../README.md) · [Quickstart](../quickstart.md) ·
[Concepts](../concepts.md)

Use `cps --help` to list commands by task and `cps COMMAND --help` for
arguments, options, and examples. For a nested command, use the full path, for example
`cps repo sync --help` or `cps repo trust rotate --help`. Follow the
synopsis for the command you are using.

The commands that change an image share their options. Without `--root`,
they change the running system described by `--config`, which defaults to
`/etc/cps/image.kdl`. With `--root IMAGE`, they change that inactive image:
they plan the change, ask for confirmation, fetch its payloads, and apply
it. `-y` confirms without a prompt, `-n` previews the change, and
`--save-plan PLAN` writes the plan for `cps fetch` and `cps apply`.
`--stage` stages a change on the running system in a trial boot
environment, and `install` and `upgrade` accept `--no-refresh` to plan from
the cached catalogs. Query and status commands read the running system
unless you pass `--root`, print text, and accept `--json` for scripts.
Signing commands take the private key as `--key`, and commands that write a
new directory or file take it as `-o`/`--output`.

## Man pages

Read the checked-in section 1 pages from the checkout.

```sh
man -l docs/reference/man/cps.1
man -l docs/reference/man/cps-install.1
man -l docs/reference/man/cps-repo.1
```

`cps(1)` lists every command. Each top-level command has its own page. A
command with subcommands documents all of them, at every depth, under
**Subcommand reference** on its page. For example, search for
`cps repo trust rotate` in `cps-repo(1)`.

These commands install the pages under your user account.

```sh
man_dir="${XDG_DATA_HOME:-$HOME/.local/share}/man"
install -d "$man_dir/man1"
install -m 0644 docs/reference/man/*.1 "$man_dir/man1/"
man -M "$man_dir" cps
```

Omit `-M` if the directory is already on your system's man search path.
For a shared installation, put the pages in `man1/` under your system's
local manual directory.

Every command exits with a status from the [exit status table](exit-status.md):
0 for success, 1 for an error, 2 for invalid usage, 3 when a check found
something, and 4 when a prompt was declined. Commands that list or inspect
state print [JSON](json.md) with `--json`.

## Commands by task

Each link opens the command's manual page (or its roff source when browsing the
repository directly; use the `man` commands above in a terminal).

| Task | Commands | Guide |
| --- | --- | --- |
| Install and upgrade a running system | [install](man/cps-install.1), [upgrade](man/cps-upgrade.1) (`upgrade --check`), [remove](man/cps-remove.1), [autoremove](man/cps-autoremove.1) | [Running system](../client/system.md) |
| Recover a change | [repair](man/cps-repair.1), [revert](man/cps-revert.1), [status](man/cps-status.1), [resume](man/cps-resume.1), [abort](man/cps-abort.1), [history](man/cps-history.1) | [Recover an interrupted change](../client/system.md#recover-an-interrupted-change) · [Abort a transaction](../client/images.md#abort-a-transaction) |
| Find packages and inspect their dependencies | [list](man/cps-list.1), [search](man/cps-search.1), [info](man/cps-info.1), [policy](man/cps-policy.1), [owner](man/cps-owner.1), [contents](man/cps-contents.1), [deps](man/cps-deps.1), [rdeps](man/cps-rdeps.1), [why](man/cps-why.1) | [Package queries](../client/queries.md) |
| Change package preferences and review configuration proposals | [freeze](man/cps-freeze.1), [unfreeze](man/cps-unfreeze.1), [mark](man/cps-mark.1), [facet](man/cps-facet.1), [variant](man/cps-variant.1), [mediator](man/cps-mediator.1), [config](man/cps-config.1) | [Image configuration](../client/configuration.md) |
| Initialize, adopt, compare, lock, or write images | [image](man/cps-image.1) (`image create`, `image adopt`, `image diff`, `image lock`, `image disk`) | [Profiles and image locks](../client/profiles.md) · [Offline disk images](../setups/disk-image.md) |
| Save, review, and apply a plan, or verify an image | [fetch](man/cps-fetch.1), [apply](man/cps-apply.1), [verify](man/cps-verify.1) | [Inactive images](../client/images.md) |
| Restore split debug symbols for static archives and objects | [debug](man/cps-debug.1) (`debug restore`) | [Restoring debug symbols](../client/configuration.md#restoring-debug-symbols-for-static-archives) · [Stripping and debug information](../maintainer/builds.md#stripping-and-debug-information) |
| Configure trust | [publisher](man/cps-publisher.1) | [Trusted publishers](../client/publishers.md) |
| Prepare and build packages | [manifest](man/cps-manifest.1), [source](man/cps-source.1), [build](man/cps-build.1), [develop](man/cps-develop.1) | [Package maintainers](../maintainer/README.md) |
| Order recipe builds, plan rebuilds, and refresh recipe pins | [recipe](man/cps-recipe.1) (`recipe order`, `recipe rebuilds`, `recipe repin`, `recipe fetch-toolchain`) | [Plan builds across recipes](../maintainer/orchestration.md) |
| Publish packages and manage the publisher trust root | [publish](man/cps-publish.1) (`publish manifests`, `publish bundle`, `publish release`), [repo](man/cps-repo.1) (`repo trust`, `repo resign`, `repo withdraw`) | [Publish and retire packages](../publisher/publishing.md) |
| Set up and serve a repository, its replicas, and LAN caches | [repo](man/cps-repo.1) (`repo init`, `repo deploy`, `repo refresh`, `repo replicate`, `repo nginx-config`) | [Quick setup](../publisher/mirrors.md#quick-setup) |
| Export, sign, sync, or refresh a mirror by hand | [repo](man/cps-repo.1) (`repo export`, `repo sign-export`, `repo refresh-metadata`, `repo sync`) | [Serve a mirror](../publisher/mirrors.md) · [Mirror clients](../client/mirrors.md) |
| Choose and rank the mirrors a client uses | [publisher](man/cps-publisher.1) (`publisher mirror list`, `publisher mirror rank`) | [Mirror lists](../client/publishers.md#mirror-lists) |
| Create, name, inspect, or switch boot environments | [boot](man/cps-boot.1) | [Boot operations](../setups/boot-operations.md) |
| Experiment with livepatches or kernel handover | [kernel](man/cps-kernel.1) | [Kernel livepatch and handover](../developer/boot-tests.md#kernel-livepatch-and-handover) |

## Configuration and data formats

KDL documents are KDL 2.0 and start with a `schema-version N kind="KIND"`
header. Names follow one rule across every kind: names are spelled out
(`architecture`, `upstream-version`), every property holding a SHA-256
digest ends in `-sha256` (`catalog-sha256`, `key-sha256`,
`bootstrap-catalog-sha256`), retention settings start with `keep-`
(`keep-cache-versions`, `keep-environments`), and a publisher's pinned trust
root is a `trust-root`. Each kind has its own schema version, so a change to one format
leaves files of every other kind valid. Every kind is at version 1.
[Format specifications](formats.md) gives the exact bytes of the signed and
persisted formats whose spelling matters (with golden fixtures under
`tests/golden` for canonical package manifests and Ed25519 keys/signatures).

| File | Where to start |
| --- | --- |
| KDL `package-manifest` | [Actions, dependency declarations, and versions](../maintainer/manifests.md), and the [canonical text CPS signs](formats.md#canonical-manifest-text) |
| Signed publisher catalog root and shards in JSON, version 1 | [Signed catalog format](../publisher/publishing.md#signed-catalog-format) |
| Publisher trust root in JSON, version 1 | [Publisher trust root](../publisher/publishing.md#publisher-trust-root) |
| KDL `build-recipe`, `toolchain-config`, and `build-worker` | [Pinned toolchains, sources, and limits](../maintainer/builds.md) |
| KDL `git-package` and `git-toolchain` | [Package definitions and default toolchains for Git installs](../maintainer/git.md) |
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
| Publisher bootstrap descriptor in JSON, version 1 | [Signed mirror release notes](../publisher/mirrors.md#publishing-and-verifying-signed-mirror-release-notes) |

## Regenerate the man pages

[`generate-man.py`](generate-man.py) builds every page from the help of a
built CPS binary. It runs `cps --help` and `cps COMMAND --help` for each
command and subcommand with `LC_ALL=C` and `NO_COLOR=1`, and turns the
description, usage line, arguments, commands, and options into roff. The
first sentence of a command's description becomes its page summary.
Command names, syntax, and option descriptions come from the clap
definitions and doc comments in `src/cli.rs`, so edit help there, never
the generated pages. The `cps(1)` description, files, and examples are
fixed text in the script.

Build CPS and regenerate from the repository root using Python 3.

```sh
cargo build --locked --bin cps
python3 docs/reference/generate-man.py --cps target/debug/cps
python3 docs/reference/generate-man.py --cps target/debug/cps --check
```

Regeneration writes `cps.1` and one `cps-COMMAND.1` per top-level command
to `docs/reference/man/`, or to `--output DIR`, removes pages for
commands that the CLI does not have, and updates the `doc.man` file list in
[`packaging/cps.kdl`](../../packaging/cps.kdl). With `--check`, the script writes nothing
and exits with status 1 if any page is missing, stale, or differs from the CLI,
or if `packaging/cps.kdl` does not match. CI runs the check after building
CPS. Commit the regenerated pages (and any manifest update) with the help change.
