# Package a project for direct Git installation

[Documentation](../README.md) · [Package maintainers](README.md)

If you want users to build and install your project straight from Git without setting up a separate recipe repository or publishing pipeline, drop a single `cps.kdl` file at the root of your repo. It combines a package manifest and a build recipe into one file.

## On this page

- [Write a `cps.kdl` file](#write-a-cpskdl-file)
- [Choose a toolchain](#choose-a-toolchain)
- [Install and track a branch](#install-and-track-a-branch)
  - [Versions of tracked commits](#versions-of-tracked-commits)
- [Require signed commits or tags](#require-signed-commits-or-tags)

## Write a `cps.kdl` file

Put `cps.kdl` at the root of your Git repository, starting with `schema-version 1 kind="git-package"` followed by one `package` node and one `build` node:

```kdl
schema-version 1 kind="git-package"
package "demo/hello" version="1.0.0-0" {
    file "usr/bin/hello" mode="0755"
}
build architecture="x86_64" epoch=1700000000 {
    toolchain "default"
    script """
    tar -xf "$CPS_SOURCES/git.tar"
    install -Dm755 hello "$DESTDIR/usr/bin/hello"
    """
}
```

Both blocks work like ordinary CPS manifests and build recipes, with two small differences to keep the file self-contained:

- Inside `package`, omit `publisher` (CPS assigns its local publisher), declare `version`, and list every installed file explicitly (`collect` rules only exist in [recipe templates](builds.md#collecting-installed-files)). Every installed file must still be declared, and CPS still [strips ELF objects](builds.md#stripping-and-debug-information) into `debug.symbols`. See [Write a package manifest](manifests.md).
- Inside `build`, omit `manifest` and `version`. CPS automatically pins the manifest and provides `$CPS_SOURCES/git.tar` containing the selected commit; any additional `source` entries work like a normal [build recipe](builds.md#recipe-structure).

## Choose a toolchain

For scripts or simple builds that only need a shell, `tar`, `install`, and core utilities, write `toolchain "default"`. The signed base profile ships `system/git-build`, and CPS reads `/usr/share/cps/git-build/toolchain.kdl` automatically.

If your project needs a compiler or custom tools, replace `toolchain "default"` with an explicit `toolchain solver="sat-v2"` block containing publisher pins and a matching [toolchain configuration](builds.md#building-with-several-publishers). Administrators can swap the default configuration with `git-toolchain-config "toolchains.kdl" default="toolchains.default.kdl"` in `/etc/cps/image.kdl`. The `default=` file, with `schema-version 1 kind="git-toolchain"`, holds the pins that `toolchain "default"` stands for; without it, such packages fail to build. `git-worker-config "worker.kdl"` applies [build worker settings](builds.md#sizing-the-build-worker), such as the job count, to Git builds. Git builds have no time or resource limits of their own; run `cps` under the limits you want.

Your running Btrfs system needs Git and Bubblewrap installed. Because a Git repository is untrusted input, root never runs Git directly on it: when run as root, CPS drops to the unprivileged `cps-build` account (created by `sysusers.d`) to fetch, archive, and run the build sandbox, while root verifies the commit, any required signature, the archive digest, and the build outputs against `cps.kdl` before publishing. Give `cps-build` read access to your toolchain config, keys, and toolchain payloads.

## Install and track a branch

Review `cps.kdl` and the target commit before installing.

> **Warning:** Installing a Git package grants root-level trust to whoever can push to that repository, and tracking a branch extends that trust to every future push. HTTPS authenticates the server, not the commit author, so [require signed commits or tags](#require-signed-commits-or-tags) whenever the server or its accounts are outside your control.

Install a project and let `cps upgrade` follow future commits on a branch (or pass `--commit FULL_COMMIT_ID` to pin one commit instead):

```sh
sudo cps install --git https://git.example.org/alice/hello.git --track-branch main
sudo cps upgrade
```

`--git` accepts `https://` URLs and local Git paths (`ssh://` and `git://` are rejected) and targets a configured system (`--config`, never `--root`). CPS shows the exact commit for approval before building, then presents the normal package transaction. Pass `--dry-run` to inspect available commits without building, or `--no-refresh` during an upgrade to keep the currently installed Git selections.

Later, `cps upgrade` follows tracked branches only on fast-forward updates—if someone force-pushed or rewrote history, CPS reports the rewrite and leaves the installed commit untouched. Updates are staged in a new boot environment, `cps info NAME` records the commit as the upstream version, and rolling back restores both files and commit state.

### Versions of tracked commits

If a new commit on a tracked branch does not raise `version` in `cps.kdl` above what is installed, CPS automatically bumps the packaging revision (for example, `1.0.0` or `1.0.0-0` advances to `1.0.0-1`).

> **Tip:** Bump `version` in `cps.kdl` when you cut a release. If an upstream version ends in a dash and digits (like `7.1.1-15`), write an explicit revision such as `7.1.1-15-0` so auto-allocated revisions advance cleanly to `7.1.1-15-1`.

## Require signed commits or tags

To accept commits only from trusted authors, pass `--allowed-signers` with an SSH allowed-signers file (`ssh:PATH`) or an exported OpenPGP public keyring (`openpgp:PATH`):

```sh
sudo cps install --git https://git.example.org/alice/hello.git --track-branch main \
    --allowed-signers ssh:/etc/cps/git/hello.allowed_signers
```

SSH entries must specify `namespaces="git"` or omit the namespace restriction ([`ssh-keygen(1)`](https://man.openbsd.org/ssh-keygen#ALLOWED_SIGNERS)); OpenPGP files are exported keyrings such as `gpg --export --armor KEY_ID`. The allowed-signers file or keyring must be owned by the CPS account (normally `root`) and not writable by group or others.

By default (`--require-signed commit`), CPS verifies the commit signature. Pass `--require-signed tag` to require a signed annotated tag pointing at the commit instead (lightweight tags do not count). CPS enforces the signature check before building on both initial install and every tracked-branch upgrade (still requiring fast-forward history), and verifies signatures in a root-only directory so the unprivileged build account cannot tamper with them. Because CPS stores the path to your signers file rather than copying it, editing that file rotates or revokes keys for future upgrades automatically.
