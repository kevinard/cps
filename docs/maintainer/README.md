# Package maintainers

[Documentation](../README.md) · [Concepts](../concepts.md) ·
[CLI reference](../reference/README.md)

In CPS, maintainers write declarative manifests and pinned build recipes — no
pre/post-install shell scripts, and no unpinned host build dependencies. The
publisher reviews your recipe digest and signs the finished package into a
catalog.

## Start packaging

- [Write a package manifest](manifests.md) — Declare metadata, dependencies, files, facets, variants, and layout transitions.
- [Build from pinned sources](builds.md) — Compile in offline sandboxes, collect outputs with patterns, split debug info, and sign attestations.
- [Declare systemd and kernel actions](systemd.md) — Provision users, `/var` paths, unit presets, and `kernel-install` artifacts.
- [Regenerate shared caches with triggers](triggers.md) — Replace package scripts with confined Bubblewrap triggers.

## Multi-recipe trees and Git installs

- [Plan builds across recipes](orchestration.md) — Compute build order, list soname rebuilds, and repin hashes across a repo.
- [Package for direct Git installation](git.md) — Drop a single `cps.kdl` in a Git repo so users can install commits or branches directly.

## Quick lookups

- [Facets vs. separate packages vs. variants](manifests.md#choosing-between-a-facet-a-package-and-a-variant) — Pick the right mechanism before splitting files.
- [Generated ELF library dependencies](manifests.md#generated-shared-library-dependencies) — How `cap/elf/` capabilities are derived automatically.
- [Multi-package recipes](builds.md#building-several-packages-from-one-recipe) — Emit several ordinary packages from one build.
- [Testing in a disposable image](../client/images.md) — Install, upgrade, and verify your package locally before submitting.
