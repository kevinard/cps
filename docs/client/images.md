# Manage an inactive image

[Documentation](../README.md) · [Clients](README.md)

An inactive image is a root filesystem built inside a plain directory. Use one
when you are assembling a bootable system, staging changes offline, or testing
package updates before touching a live host. (The image directory must sit on a
single filesystem.)

> **Tip:** Want a hands-on sandbox first? Follow
> [Try CPS in a disposable directory](../quickstart.md#try-cps-in-a-disposable-directory)
> to build a local repository and practice on a temporary image.

This guide also covers how every CPS transaction runs and recovers from
interruptions, which applies equally to [the running system](system.md).

## On this page

- [Change an image](#change-an-image)
- [Save, review, and apply a plan](#save-review-and-apply-a-plan)
- [How a transaction runs](#how-a-transaction-runs)
  - [Unchanged files are not hashed again](#unchanged-files-are-not-hashed-again)
  - [Write order](#write-order)
  - [Triggers](#triggers)
- [Recover an interrupted transaction](#recover-an-interrupted-transaction)
  - [Choose a recovery command](#choose-a-recovery-command)
  - [Resume](#resume)
- [Abort a transaction](#abort-a-transaction)
  - [Missing payloads and `--fetch`](#missing-payloads-and---fetch)
  - [An interrupted abort](#an-interrupted-abort)
  - [What abort cannot undo](#what-abort-cannot-undo)
- [Replace a directory with a file or symlink](#replace-a-directory-with-a-file-or-symlink)
- [Inspect transaction history](#inspect-transaction-history)
- [Verify an image and locate its state](#verify-an-image-and-locate-its-state)
- [Who may use an image](#who-may-use-an-image)
  - [Adopting an unprivileged image as root](#adopting-an-unprivileged-image-as-root)
- [Reconcile or remove packages](#reconcile-or-remove-packages)
- [Repair files or restore vendor defaults](#repair-files-or-restore-vendor-defaults)
- [Shared-library regressions](#shared-library-regressions)

## Change an image

The same commands that manage [the running system](system.md) work on an
inactive image when you pass `--root`:

```sh
cps install --root image demo/hello
cps upgrade --root image
cps remove --root image demo/hello
```

Each command plans from the image's cached catalogs, prints the proposed
changes (including payload size and any triggers or path transitions), and asks
for confirmation before fetching payloads or writing files. Pass `-y` to
confirm automatically in scripts, or `-n` to preview without changing anything.
For `upgrade` to select changes, publish a newer package version or
[synchronize your mirror](mirrors.md) first (the quickstart repository needs a
second version before `upgrade` has anything to do).

<details markdown="1">
<summary>More details: preview effects, other commands, and creating images without <code>image.kdl</code></summary>

- Previews call out follow-on effects such as
  `Replace usr/share/demo with a symbolic link to demo2`, `Recompose PACKAGE`
  (for a [facet change](configuration.md#facets-and-variants-on-an-existing-image)),
  and `Run trigger PACKAGE:NAME`.
- Settings commands (`freeze`, `unfreeze`, `mark`, `facet set`, `variant set`,
  `mediator set`) all accept `--root` (or run without it on a live host).
- `config resolve`, `install --profile`, and `install --lock` always require
  `--root`.
- To create an image without writing an `image.kdl` file, pass `--repo PATH`
  and `--trust-root PATH` directly to `cps image create` (optionally with
  `--arch ARCH`, `--facet RULE`, `--with-dependencies`, and
  `--variant NAME=VALUE`). With `--config image.kdl`, you can also override the
  primary repository via `--primary-repo PATH` or pin a release via
  `--bootstrap-catalog SHA256`.
- Run `cps install --root image --build-deps PACKAGE` to install a published
  package's
  [verified build requirements](system.md#install-a-packages-build-dependencies)
  without installing the package itself or running its recipe.

</details>

## Save, review, and apply a plan

To audit an exact change before applying it, or to separate downloading from
applying in a build pipeline, save the plan to a JSON file first:

```sh
cps upgrade --root image -n --save-plan upgrade.json
cps fetch --root image upgrade.json
cps apply --root image -n upgrade.json
cps apply --root image upgrade.json
```

`-n --save-plan` computes and saves the plan without touching the image.
`cps fetch` downloads and verifies the needed payloads into the cache,
`cps apply -n` runs an optional preflight check against cached payloads, and
`cps apply` records the journal and runs the transaction. Once the transaction
is recorded, its staged payloads let it finish completely offline.

<details markdown="1">
<summary>More details: plan format, no-op safety, and drift checks</summary>

- Saved plans use `"format": 1` and record the request, image revision,
  selected signed catalogs, and every planned write. Package selectors inside a
  saved plan always use exact version spellings from the package ID (see
  [package selectors](queries.md#package-selectors-and-versions)).
- A request that changes nothing (such as `upgrade` on an up-to-date image, or
  applying a no-op plan) prints `Nothing to do.` and commits no revision.
- A saved plan applies only to the exact revision it was created against. If
  another change commits first, `apply` fails with `stale plan for revision N`
  so you can plan again.
- If an unchanged managed path no longer matches its manifest, `apply` stops
  with `pre-existing drift` for that path.
  [Repair the image](#repair-files-or-restore-vendor-defaults) and plan again.

</details>

## How a transaction runs

Every mutating command (`install`, `upgrade`, `remove`, `apply`, `boot stage`,
and configuration updates) runs the same five-step journaled transaction:

1. **Check.** Verifies the plan against the image revision and catalog pins,
   stages and verifies new payloads, checks unchanged paths, and (on x86-64 and
   AArch64) runs the [shared-library check](#shared-library-regressions).
2. **Record.** Writes the transaction journal before modifying a single target
   file. The journal stores only the delta from the committed revision, so its
   size scales with the change rather than the whole image.
3. **Write files.** Syncs each new file before renaming it into place and syncs
   each changed directory once before advancing journal progress.
4. **Run actions.** Runs systemd actions (`sysusers`, `tmpfiles`, `presets`),
   then [triggers](#triggers) whose watched paths changed, then
   `kernel-install` if a kernel changed or an initramfs was regenerated.
5. **Check again and commit.** Verifies every managed path against the new
   state, commits the updated database records in a single SQLite transaction,
   and advances the image revision.

On a running system, CPS also stops active services whose units are being
removed before writing files, and reloads systemd and restarts affected
services after the final check (see
[how live changes apply](system.md#how-live-changes-apply)). Because `resume`
rebuilds the next state from the committed revision and checks each path
against both old and new contents, an interruption at any point can be safely
resumed or aborted.

### Unchanged files are not hashed again

To keep transaction time proportional to the packages you change rather than
the whole image, CPS records each hashed managed file's inode, size,
timestamps, mode, and owner. On later transactions and `verify --quick`, CPS
trusts any file whose `stat` record still matches and hashes only the rest.

<details markdown="1">
<summary>More details: how fingerprints and <code>ctime</code> work</summary>

- Linux updates a file's change time (`ctime`) on every write, metadata edit,
  rename, or extended-attribute change (including file capabilities), and user
  programs cannot move it backward.
- Files modified within the last **two seconds** are not recorded because
  filesystems use a coarse clock for `ctime`.
- Staged Btrfs snapshots keep their inodes and change times, so fingerprint
  records carry over directly. A copied root (such as an
  [offline disk image](../setups/disk-image.md)) gets fresh inodes, so CPS
  hashes its files once and records them again.
- After systemd actions, triggers, and kernel preparation, CPS checks every
  managed path the same way, hashing files written by the transaction or
  modified by actions. The shared-library check also reuses recorded ELF
  metadata for unchanged files.

</details>

### Write order

CPS writes files in strict dependency order (recorded inside the saved plan) so
even a program launched mid-transaction on a live host finds new libraries
before the new binaries that need them.

<details markdown="1">
<summary>More details: exact write sequence</summary>

1. Directories are created first.
2. Each package's files are written *after* every package it requires,
   including providers of required capabilities such as generated
   `cap/elf/...` sonames.
3. Within a package, shared libraries go first, other files next, and
   executables last.
4. Symlinks are written *after* the file creating their target (so an upgraded
   `libz.so.1` never points at a `libz.so.1.3.1` that does not exist yet).
5. Directory-to-file/symlink transitions (and the reverse) swap atomically once
   the new contents are ready (see
   [Replace a directory with a file or symlink](#replace-a-directory-with-a-file-or-symlink)).
6. Removals run last, removing dependents before the packages they depend on.

</details>

### Triggers

Instead of arbitrary package maintainer scripts, CPS rebuilds shared derived
files (such as schema, icon, and font caches, the hardware database, or an
initramfs) using confined [triggers](../maintainer/triggers.md).

Each needed trigger runs once per transaction after files are written, shown in
run order as `Run trigger PACKAGE:NAME`. CPS runs handlers inside Bubblewrap
(`/usr/bin/bwrap` must be present on the host) with read-only access to the
image, no network access, and write permission only for their declared outputs.

<details markdown="1">
<summary>More details: trigger rules, sandboxing, and failures</summary>

- A trigger runs whenever a package adds, modifies, or removes a watched path,
  the trigger's own package is installed or upgraded, another trigger generates
  a path it watches, or a facet or variant change adds or removes watched files.
- When building an image as a non-root user, the handler runs as root inside a
  user namespace (the host must allow unprivileged user namespaces, and
  generated files are owned by your user).
- Any write outside declared outputs fails the handler and nothing reaches the
  image. Handler output goes to stderr.
- Generated outputs belong to the trigger's package, are skipped by `verify`
  content checks, and are removed automatically when the trigger goes away.
- If a handler exits non-zero or exceeds its timeout (**300 seconds** unless
  the trigger sets another), CPS stops with an error like
  `trigger test/summary:summary failed with exit status: 42`. Package files are
  already in place and `cps status --root image` reports
  `Offline actions pending`. Fix the cause in the image and
  [resume](#recover-an-interrupted-transaction) (finished triggers are
  journaled, so resume runs only the remaining ones), or
  [abort](#abort-a-transaction) if the handler is broken.
- On a running system, a trigger whose outputs can touch a boot-sensitive path
  (such as an initramfs under `usr/lib/modules`) causes CPS to
  [stage the change for the next boot](system.md#stage-changes-for-the-next-boot).

</details>

## Recover an interrupted transaction

If a transaction stops before committing, its journal and staged payloads stay
inside the image, the committed revision does not move, and CPS refuses new
plans until you finish or undo it.

Start by checking the image or saved plan:

```sh
cps status --root image
cps status --root image --plan upgrade.json
```

`cps status` shows the pending plan, its phase (`File writes pending`,
`Offline actions pending` or `Live actions pending`, or `Abort in progress`),
and the command to run next. Add `--json` for scripts (JSON uses snake_case
phase names; text replaces underscores with spaces):

| Phase | Meaning |
| --- | --- |
| `planned` | The plan can still be applied. |
| `payload_validated` | The plan can still be applied and `--validate` verified its cached payloads. |
| `applying` | This plan is pending. Resume it or abort it. |
| `aborting` | This plan is being aborted. Finish the abort. |
| `blocked` | A different plan is pending. |
| `superseded` | The image moved to another revision. Plan again. |
| `applied` | The plan committed. `revision` is the revision it created. |

For the extra boot phases reported on a running system, see
[Follow a saved plan](system.md#follow-a-saved-plan).

### Choose a recovery command

| Situation | Running system | Inactive image |
| --- | --- | --- |
| The process was interrupted, or a trigger, systemd action, or kernel preparation failed and you fixed the cause | `sudo cps resume` | `cps resume --root image`, or `apply` with the same plan |
| Resume reports that managed files are damaged | `sudo cps resume --repair` | `cps resume --root image --repair` |
| You no longer want the change, or cannot fix its cause | `sudo cps abort` | `cps abort --root image` |
| Abort lists payloads it cannot find | add `--fetch` | add `--fetch` |
| An abort was interrupted or a trigger failed during it | run `sudo cps abort` again | run `cps abort --root image` again |
| No transaction is pending, but managed files are damaged | `sudo cps repair` | [`cps repair --root image`](#repair-files-or-restore-vendor-defaults) |
| You want the vendor default of an edited configuration file | `sudo cps revert PATH` | [`cps revert --root image PATH`](#repair-files-or-restore-vendor-defaults) |
| A staged change waits for a reboot that you no longer want | `sudo cps boot discard-trial` | |

> **Tip:** `resume` is usually what you want because it finishes the planned
> work offline from staged payloads. `abort` rolls back to the committed
> revision. `repair` and `revert` are normal transactions for a clean image
> with no pending transaction, and a staged boot change never modifies the
> running root so you [discard the trial](../setups/btrfs.md#retention-and-pruning)
> instead of aborting.

### Resume

Finish an interrupted transaction from its verified journal and staged payloads
(or re-run `cps apply` with the same saved plan):

```sh
cps resume --root image
```

If `resume` reports that managed files differ, or after an `inconsistent image`
report from offline actions, re-run with `--repair`. CPS restores damaged paths
in the pending state from verified staged or cached payloads (including during
file writes) while keeping your local edits to preserved configuration files.

## Abort a transaction

When a transaction cannot finish (for example, a trigger keeps failing) or you
no longer want the change, roll the image back to its committed revision:

```sh
cps abort --root image
```

(On a running system, omit `--root`; see
[Recover an interrupted change](system.md#recover-an-interrupted-change).)

`abort` reverses every journaled write, re-runs systemd actions and triggers
for the committed packages, and removes the pending record. Your committed
revision and history stay untouched, so the same saved plan can still be
applied later.

<details markdown="1">
<summary>More details: what abort restores step by step</summary>

1. Reverses every journaled write in reverse order: restores files, links, and
   directory metadata; relinks hard-link aliases to restored targets; copies
   moved or adjusted local configuration back; removes vendor proposals staged
   under `config-updates`; and reverses completed directory <-> file or symlink
   transitions. Any path that already differed from its manifest before
   planning (such as a locally changed mode) returns to that local state
   (`verify` reports it as before, and `repair` can fix it).
2. Re-runs systemd actions and triggers for the committed packages: restored
   watched paths re-trigger, triggers the transaction had removed run again for
   their restored packages, outputs of newly added triggers are deleted, and if
   a trigger regenerates the committed kernel's initramfs, abort prepares that
   kernel again.
3. Restores catalog archives and build receipts replaced by the pending record,
   drops file fingerprint records for every journaled path, and clears the
   pending record.

</details>

### Missing payloads and `--fetch`

Before touching the filesystem, `abort` checks that it can restore every path
not already in its pre-transaction state using staged payloads, already
restored paths, and each publisher's payload cache (which keeps payloads for
installed packages and saved plans). If anything is missing, `abort` changes
nothing and lists each path with its payload digest, size, and committed
package.

Fetch the missing payloads from each publisher's mirror and abort in one step:

```sh
cps abort --root image --fetch
```

> **Warning:** `--fetch` only downloads payloads whose digests and sizes are
> pinned by committed manifests. Unpackaged content (such as a locally edited
> config file already replaced by a `revert` plan) cannot be fetched. Restore
> those paths from your own backup and re-run `abort`, or finish with `resume`.

### An interrupted abort

Abort is journaled just like `apply`. As soon as CPS records the abort
decision, the transaction can only move backward: `cps status` reports
`Abort in progress`, `cps status --plan` reports `aborting`, and `cps apply`
with the same plan refuses.

Re-run `cps abort` to finish an interrupted abort (`cps resume` also finishes
an in-progress abort, though only `abort --fetch` downloads missing payloads).
Because each restored path is checked against both pre- and post-transaction
states and finished triggers are journaled, finishing an abort is idempotent
and runs only remaining triggers. If a post-abort check finds a path matching
neither state, CPS reports `aborting left an inconsistent image` so you can fix
that path and run `abort` again.

### What abort cannot undo

Abort restores managed paths only:

- It cannot remove user accounts already created by an offline `sysusers`
  action.
- It cannot delete a different kernel already prepared by the transaction
  (prepared kernels are stored by their packaged files and stay unused). A
  committed kernel re-prepared for a regenerated initramfs shares its artifacts
  with the committed revision, so `abort` prepares it once more.

## Replace a directory with a file or symlink

A release can atomically turn a directory into a file or symlink (like a merged
`/usr` turning `bin` into a link to `usr/bin`), or the reverse, in one
transaction. See
[Change the file layout between versions](../maintainer/manifests.md#change-the-file-layout-between-versions)
for how packages declare this.

CPS never discards or silently moves local content. If a directory being
replaced holds anything the transaction would not remove, planning stops before
changing anything and lists every blocking path with its reason:

```text
cps: cannot replace directory usr/share/demo: this transaction would not remove these paths beneath it:
  usr/share/demo/local.txt (not managed by CPS)
Move or remove them, or restore vendor configuration with revert, then plan again
```

Possible reasons are `not managed by CPS`, `locally modified configuration`,
`retained local configuration` (left behind by an earlier removal), and
`kept by this transaction`. Move or remove those paths, or
[revert](#repair-files-or-restore-vendor-defaults) modified configuration to
its vendor default, then plan again. Locally edited configuration that the
release relocates outside the directory moves automatically with your edits
intact, and [trigger](../maintainer/triggers.md) outputs do not block the
transition (they leave with the old directory and regenerate as needed,
including if an abort reverses the transition).

<details markdown="1">
<summary>More details: how the atomic swap and recovery work</summary>

CPS builds the complete replacement (file, symlink, or full directory tree)
inside the image's private staging directory, syncs it, and swaps it with
`renameat2(RENAME_EXCHANGE)` after writing target dependencies like `usr/bin`.
The old object (now in staging) is removed without following its symlinks. All
paths resolve beneath the image root without following symlinks or crossing
mounts (a mount point inside a replaced directory stops the plan).

On filesystems without `RENAME_EXCHANGE`, CPS renames the old object to
staging, syncs, and renames the replacement into place (leaving the path
briefly absent, syncing after each step). Both `resume` and `abort` handle
every intermediate state:

| On-disk state | Resume | Abort |
| --- | --- | --- |
| Old object in place, partial replacement in staging | Rebuilds the replacement and swaps it in | Removes the staged replacement |
| New object in place, old object in staging | Removes the old object | Rebuilds the old object from payloads and swaps it back |
| Path absent, old object in staging (fallback only) | Renames the replacement into place | Renames the old object back |

</details>

## Inspect transaction history

List completed transactions or inspect one by its SHA-256 digest:

```sh
cps history --root image
cps history --root image PLAN_SHA256
```

Without a digest, `history` prints the newest **20** completed plans (adjust
with `--limit`), showing each revision and operation. With `PLAN_SHA256`, it
prints the recorded request, package changes, catalog digests, and planned
action counts. Add `--json` to either form for scripts.

History commits alongside image state, works offline, and carries forward into
staged boot environments. Aborted transactions leave no entry, and to keep
independently built images byte-for-byte reproducible, history orders entries
by commit order within a revision and omits wall-clock timestamps.

## Verify an image and locate its state

Check that an image's files, metadata, and signatures match its installed
manifests:

```sh
cps verify --root image
cps verify --root image --quick
cps verify --root image --pristine
```

| Mode | What it checks | Best used when |
| --- | --- | --- |
| Full `cps verify` | Hashes every managed file, verifies directories, links, modes, owners, installed manifests against their signed documents, and signed catalog archives. | Auditing for tampering below the filesystem (block-device edits or clock-rollback changes). |
| `cps verify --quick` | Trusts recorded [file records](#unchanged-files-are-not-hashed-again) and stored manifests (read-only; never writes records), checks directories, links, modes, owners, path records, and shutdown `/etc` merge completion, and hashes only changed or unrecorded files. | Fast health checks (used by the boot health check and direct UEFI trial promotion). |
| `cps verify --pristine` | Checks all package paths (including preserved configuration and implicit directories), flags unmanaged paths outside image state (including anything in `var` or a missing `var` directory), and rejects unexpected hard links to regular files and undeclared extended attributes on managed regular files and directories. | Validating a freshly assembled offline root *before* provisioning or booting. |

<details markdown="1">
<summary>More details: scoping, <code>--pristine</code> rules, and image state location</summary>

- Pass `verify NAME` or `verify --path /path` (both accept `--quick`) to scope
  on-disk checks to specific packages or paths while still verifying image
  metadata.
- `verify` refuses to run while a transaction is pending. Pass `--json` for
  machine-readable findings; both `verify` and `image diff` exit with status
  `3` when problems or differences are found (see
  [exit statuses](../reference/exit-status.md)).
- In `--pristine` mode, trigger outputs count as owned (their contents are not
  checked), as does state written by installed packages'
  [systemd actions](../maintainer/systemd.md): `sysusers` account databases,
  `tmpfiles` paths and their parent directories, and preset enablement links
  pointing to units under `/usr/lib/systemd/system`. Local configuration (such
  as a unit mask or an administrator's tmpfiles file) is still reported, so use
  regular `verify` after provisioning or booting.
- Every image stores its database (`state.sqlite`, image format `1`, SQLite
  application ID `CPSI`), transaction staging, prepared kernel files, and
  [vendor configuration proposals](../maintainer/manifests.md#filesystem-actions)
  under `/usr/lib/sysimage/cps/`. This directory must live on the image root's
  own filesystem (on Btrfs, the root subvolume) so each snapshot carries the
  exact database matching its files. After a transaction commits or aborts, CPS
  clears recovery copies in `/usr/lib/sysimage/cps/stage`.

</details>

## Who may use an image

Because CPS trusts an image's publishers, trust roots, and pending journal as
the caller's own configuration, it only operates on an image owned exclusively
by the current user. The image root, `/usr`, `/usr/lib`, `/usr/lib/sysimage`,
the state directory and its `stage` directory, the lock, `state.sqlite`, and
adjacent SQLite files must all be owned by the invoking user and not writable
by group or others. Root operates only on root's images, and a regular user
only on their own.

### Adopting an unprivileged image as root

When a non-root user builds an image (like a disk image
[built without root](../setups/disk-image.md)), CPS writes every file as that
user while manifests still record `root` ownership. Once root needs to manage
that image (for example, after booting from it), run `cps image adopt` once:

```sh
sudo cps image adopt --root /
```

`adopt` requires an explicit `--root IMAGE`, a clean image with no pending
transaction, and a non-root owner (it refuses if the image already belongs to
root).

> **Warning:** If adoption is interrupted (for example by a crash or failed
> check), an adoption marker remains in image state and all other CPS commands
> refuse to touch the image until you re-run `cps image adopt`. Always adopt
> *before* staging changes or capturing environments, because snapshots taken
> earlier stay owned by the original user.

<details markdown="1">
<summary>More details: adoption steps and <code>/var</code> handling</summary>

What `cps image adopt` does:

1. Verifies package files against their manifests using `verify --quick`
   semantics, then writes an adoption marker in image state.
2. Transfers every path owned by that user on the image's own filesystem to
   root, preserving set-ID bits and file capabilities while leaving mounted
   filesystems and nested subvolumes (like shared `/var`) untouched.
3. Runs `systemd-sysusers` for any package-declared accounts missing from the
   image, and applies manifest owners, groups, and file capabilities to every
   existing package path.
4. Verifies every package path against those owners (hashing files whose owner
   changed), records root as the image owner, and removes the marker.

Note on `/var`: `/var` is never part of an image. `cps image create` requires
either an empty directory or one holding only an empty `var` directory (such as
a freshly mounted `/var` subvolume prepared by an installer), creates `var` as
an empty mount point for the
[`/var` shared between boot environments](../setups/btrfs.md#share-var-between-boot-environments),
and never writes inside it on an inactive image (offline systemd actions defer
`/var` tmpfiles rules to boot, and trigger handlers see an empty `/var`). See
[Packages never ship /var](../maintainer/manifests.md#packages-never-ship-var-declare-it-with-tmpfilesd-and-sysusersd).

</details>

## Reconcile or remove packages

Use these commands to converge an inactive image to a specific package list or
clean up packages offline:

```sh
cps install --root image --exact NAME ...
cps remove --root image NAME ...
cps autoremove --root image -n
```

`install --exact` converges the image to just the named packages and their
required dependencies, previewing any removals. `remove` uninstalls packages
offline from committed state and refuses if anything remaining still depends on
them. `autoremove` drops unused automatic dependencies while keeping compatible
alternatives and matching conditional dependencies (run
`cps mark --root image explicit NAME` first for any dependency you want to
keep).

Both `install --exact` and `remove` preserve locally edited files marked
`preserve=#true`. You can also save any install, remove, or upgrade plan and
apply it to a copy of the image, or stage it in a Btrfs snapshot with
[`cps boot stage`](../setups/btrfs.md#capturing-a-running-btrfs-root).

## Repair files or restore vendor defaults

When managed files inside an inactive image are damaged or missing, or when you
want to drop local edits to a config file, use `repair` and `revert`:

```sh
cps repair --root image
cps repair --root image --path /usr/bin/example
cps revert --root image /etc/example.conf
```

`repair` checks all installed packages (or the specific package names you pass)
and restores damaged files, symlinks, missing directories, and explicit
directory permissions/ownership from verified cached or local payloads. Use
`--path` to repair one exact path along with any needed parent directories or
hard links. Local edits and deletions on `preserve=#true` files are left intact
(metadata-only repair on present preserved files works offline); resolve any
path-type conflicts involving directories or special files before retrying.

`revert` intentionally replaces an edited or removed `preserve=#true` file with
the installed package's default payload and clears any pending vendor proposal
for that path.

## Shared-library regressions

On **x86-64** and **AArch64**, CPS checks before touching any files that no
managed ELF binary loses a compatible managed interpreter or shared library
that worked before. This check runs automatically on `install` (including
`--exact`, `--profile`, `--lock`, and `--build-deps`), `upgrade`, `remove`,
`autoremove`, and facet, variant, or mediator changes, whether applied live,
staged, or via a saved plan. Any failure names every affected package, ELF
path, and missing or incompatible library.

To preflight cached payloads, filesystem metadata support, and ELF regressions
on a saved plan ahead of time without touching the image revision or journal:

```sh
cps fetch --root image upgrade.json
cps apply --root image -n upgrade.json
```

(`cps apply` still repeats these checks against the current image.) To audit an
already-installed image's managed ELF closure without needing a baseline or
repository, run `cps verify --root image --runtime` (using default search
directories or ordered `--library-dir` arguments).

<details markdown="1">
<summary>More details: ELF resolution rules and test suite</summary>

- For each shared library, CPS searches the object's `DT_RUNPATH` or `DT_RPATH`
  (including `$ORIGIN`), then the applicable default directories (`/usr/lib`,
  `/lib`, `/usr/lib64`, `/lib64`), following managed links and checking both
  ELF compatibility and required GNU version nodes.
- The check runs after staging verified payloads and before recording the
  transaction. It models managed library resolution and catches regressions
  from a verified baseline; unmanaged libraries, loader cache/environment
  settings, and runtime `dlopen` calls are outside its scope.
- Because packages carry
  [generated shared-library capabilities](../maintainer/manifests.md#generated-shared-library-dependencies),
  the solver already blocks removals, autoremoves, or upgrades that drop the
  last provider of a required soname or GNU version node. This check acts as a
  safety net for interpreters, facet changes, `DT_RUNPATH` shadowing, and
  facet- or variant-selected consumers.
- In a source checkout, run `bash tests/elf-transactions.sh` to exercise solver
  refusals of removals and soname bumps, an install shadowing a working
  library, interpreter removal, a facet change, pre-existing drift, and a
  compatible replacement.

</details>
