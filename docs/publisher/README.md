# Publishers

[Documentation](../README.md) · [Concepts](../concepts.md) ·
[CLI reference](../reference/README.md)

A publisher signs the catalogs that clients trust. You can run a one-key local
repository for testing, or scale up to offline threshold root keys, verified
reproducible builds, signed release profiles, and replicated HTTPS mirrors.

> **Tip:** Starting a new mirror from scratch? Jump straight to the
> [4-command quick setup](mirrors.md#quick-setup) (`cps repo init`, `deploy`,
> `replicate`, and `nginx-config`).

## Guides

- [Publish and retire packages](publishing.md) — Create trust roots, sign batch releases and livepatches, enable file indexes, rotate keys, and withdraw packages.
- [Define signed release profiles](profiles.md) — Validate whole-image compositions, upgrade paths, ELF links, phased rollouts, and security advisories.
- [Archive and verify build evidence](rebuilds.md) — Archive recipes and sources, inspect attestations, track reproducibility status, verify independent rebuilds, and enforce builder trust.
- [Export and serve a mirror](mirrors.md) — Deploy an HTTPS origin, run full replicas and NGINX LAN caches, use external signers, and rotate TUF roots.
- [Serve debug symbols over debuginfod](debuginfod.md) — Export a static debuginfod tree so debuggers fetch symbols by build ID.
- [Keep release tracks](tracks.md) — Branch a supported release from a published catalog without rebuilding, keep its fixes separate, and end it with a named successor.
- [canopa-tools](https://github.com/kevinard/canopa-tools) — Build whole recipe repositories, publish them from CI, and rehearse and promote releases from separate hosts.
