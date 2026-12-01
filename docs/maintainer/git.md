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

Put `cps.kdl` at the root of your Git repository. Start it with `schema-version 1 kind="git-package"`, followed by one `package` node and one `build` node:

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

Both blocks work like ordinary CPS manifests and build recipes, with a few small differences to keep the file self-contained:

- Inside `package`, leave out `publisher` (CPS assigns its local publisher for you). Declare `version` and list every installed file explicitly, since `collect` rules only exist in [recipe templates](builds.md#collecting-installed-files). Every file your script installs still has to be declared, and CPS still [strips ELF objects](builds.md#stripping-and-debug-information) into the `debug.symbols` facet. See [Write a package manifest](manifests.md) for everything else you can put in `package`.
- Inside `build`, leave out `manifest` and `version` nodes. CPS automatically pins the manifest and provides a pinned `git.tar` archive of the files committed at the selected commit. Any extra `source` entries work just like a standard [build recipe](builds.md#recipe-structure) using pinned HTTPS downloads.

## Choose a toolchain

For scripts or simple builds that only need a shell, `tar`, `install`, and core utilities, write `toolchain "default"`. The signed base profile ships `system/git-build`, and CPS reads `/usr/share/cps/git-build/toolchain.kdl` automatically to provide those tools from a local signed catalog.

If your project needs a compiler or custom build tools, replace `toolchain "default"` with an explicit `toolchain solver="sat-v2"` block containing publisher pins and a matching [toolchain configuration](builds.md#building-with-several-publishers).

Administrators can swap out the default Git toolchain configuration by setting `git-toolchain-config "toolchains.kdl"` in `/etc/cps/image.kdl`. To keep `toolchain "default"` working alongside that custom file, place a pinned toolchain block next to it in `toolchains.default.kdl` with the header `schema-version 1 kind="git-toolchain"`.

### How CPS isolates Git builds

Your running Btrfs system needs Git and Bubblewrap installed. Because a Git repository is untrusted input (Git can run helper programs named in repository config), root never runs Git directly on the repo.

Whenever CPS runs as root (via `sudo`, `doas`, `run0`, or a timer), it drops to the unprivileged `cps-build` account to fetch the repository, archive the commit, and run the build sandbox. Root then verifies the commit, any required signature, the archive digest, and the build outputs before publishing the package.

<details markdown="1">
<summary>Privilege separation and verification details</summary>

- The `cps` package creates the `cps-build` system account via `sysusers.d`. Give `cps-build` read access to the toolchain configuration, its keys, and pinned toolchain payloads, and avoid reusing that account for anything else.
- Root reads the commit and `cps.kdl` reported by Git, checks any required signature itself, hashes the source archive, reads build outputs without following symlinks, and publishes the package only when the expanded manifest matches `cps.kdl` exactly. The `cps-build` account cannot slip in extra files or change modes or owners.
- `cps install --git` targets a configured system (`--config`, defaulting to `/etc/cps/image.kdl`) and cannot be combined with `--root`. When a non-root user runs against a custom `--config` system, CPS runs every step as that user.

</details>

## Install and track a branch

Review `cps.kdl` and the target commit before installing.

> **Warning:** Installing a Git package gives root-level trust to whoever can push to that repository, since packages install files and can ship services that run as root. Tracking a branch extends that trust to every future push. HTTPS authenticates the Git server, not the commit author, so [require signed commits or tags](#require-signed-commits-or-tags) whenever the server or its accounts are outside your control.

To install a project and let `cps upgrade` follow future commits on a branch:

```sh
sudo cps install --git https://git.example.org/alice/hello.git --track-branch main
sudo cps upgrade
```

CPS prints the exact commit for you to approve before building, then shows the normal package transaction. If you want a single pinned commit instead of tracking future pushes, pass `--commit FULL_COMMIT_ID` instead of `--track-branch`.

Later, `cps upgrade` checks tracked branches for new commits that fast-forward from the installed commit. If someone force-pushed or rewrote the branch, CPS reports the rewrite and leaves your installed commit alone. Tracked updates are staged in a new boot environment, `cps info NAME` shows the installed commit as the upstream version, and rolling back the boot environment restores both the files and the commit record.

<details markdown="1">
<summary>Remote rules, offline flags, and catalog behavior</summary>

- `--git` accepts `https://` URLs and local Git repository paths. `ssh://` and `git://` URLs are rejected.
- Pass `--dry-run` to inspect available Git commits without building, or `--no-refresh` to keep the currently installed Git selections during an upgrade.
- Git packages can depend on packages from any configured publisher, and their signed local catalog is shared across boot environments so offline repair still works.

</details>

### Versions of tracked commits

If a new commit on a tracked branch does not raise `version` in `cps.kdl` above what is already installed, CPS automatically bumps the packaging revision. Because CPS compares versions by [version ordering](manifests.md#versions), `1.0.0` has the same meaning as `1.0.0-0`, so the next build becomes `1.0.0-1`.

> **Tip:** Bump `version` in `cps.kdl` when you cut a new release. If your upstream version ends in a dash and a number (like `7.1.1-15`), include an explicit revision such as `7.1.1-15-0` so auto-allocated revisions advance cleanly to `7.1.1-15-1`.

## Require signed commits or tags

To accept commits only from trusted authors, pass `--allowed-signers` with either an SSH allowed-signers file (`ssh:PATH`) or an exported OpenPGP public keyring (`openpgp:PATH`):

```sh
sudo cps install --git https://git.example.org/alice/hello.git --track-branch main \
    --allowed-signers ssh:/etc/cps/git/hello.allowed_signers
```

SSH entries must specify `namespaces="git"` or omit the namespace restriction (see [`ssh-keygen(1)`](https://man.openbsd.org/ssh-keygen#ALLOWED_SIGNERS)). OpenPGP files are exported keyrings such as `gpg --export --armor KEY_ID`, and CPS checks signatures against a private keyring containing only those keys.

By default (`--require-signed commit`), CPS checks the signature on the commit itself. Pass `--require-signed tag` to require a signed annotated tag pointing at the commit instead; CPS fetches tags for that check, and lightweight tags do not count.

### How signature checks are enforced

CPS checks your signature policy before building on the initial install and on every tracked-branch upgrade. A missing or untrusted signature aborts the build and leaves the installed commit untouched. Even with a valid signature, upgrades still must fast-forward from the installed commit, so a signed commit on a rewritten branch is rejected.

Because CPS stores the path to your allowed-signers file rather than copying its contents, editing that file rotates or revokes keys for future upgrades automatically.

<details markdown="1">
<summary>File ownership and tamper-resistant verification details</summary>

- The allowed-signers file or OpenPGP keyring must be owned by the CPS account (normally `root`) and must not be writable by group or others.
- The unprivileged build account only dumps raw commit or tag objects with `git cat-file`. CPS verifies that the raw bytes hash to their object IDs, separates each signature from the signed payload just as Git does, and runs `ssh-keygen -Y find-principals`/`verify` or `gpg --verify` in a directory writable only by the CPS account. The build account cannot tamper with the signers or the verification result.

</details>
