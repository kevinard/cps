# Manage a running Btrfs system

[Documentation](../README.md) · [Clients](README.md)

On an installed Canopa machine, CPS commands act on your running Btrfs root
using `/etc/cps/image.kdl` (pass `--config PATH` for another file). See
[Set up Btrfs boot environments](../setups/btrfs.md) for initial setup and
[How a transaction runs](images.md#how-a-transaction-runs) for the underlying
journaled transaction model.

## On this page

- [Search, install, and upgrade](#search-install-and-upgrade)
- [Check updates and diagnose held packages](#check-updates-and-diagnose-held-packages)
- [Live-only and unattended upgrades](#live-only-and-unattended-upgrades)
  - [Configure unattended upgrades](#configure-unattended-upgrades)
  - [Let an external scheduler own upgrades](#let-an-external-scheduler-own-upgrades)
- [Remove packages and select publishers](#remove-packages-and-select-publishers)
- [Freeze packages and change settings](#freeze-packages-and-change-settings)
- [How live changes apply](#how-live-changes-apply)
- [Stage changes for the next boot](#stage-changes-for-the-next-boot)
  - [Local changes before the reboot](#local-changes-before-the-reboot)
  - [Switch to a staged kernel with handover](#switch-to-a-staged-kernel-with-handover)
  - [Apply a livepatch](#apply-a-livepatch)
- [Recover an interrupted change](#recover-an-interrupted-change)
- [Follow a saved plan](#follow-a-saved-plan)
  - [Prepare a trial without selecting it](#prepare-a-trial-without-selecting-it)
- [Repair, restore defaults, and verify](#repair-restore-defaults-and-verify)
- [Rebuild or customize a package](#rebuild-or-customize-a-package)
- [Install a package's build dependencies](#install-a-packages-build-dependencies)

## Search, install, and upgrade

Everyday package management follows a simple loop: search for a package,
install it, check for system updates, and apply them:

```sh
cps search htop
sudo cps install apps/htop
sudo cps upgrade --check
sudo cps upgrade
cps status
```

Before downloading or modifying files, `install` and `upgrade` solve
dependencies and preview the plan (packages, service reloads/restarts,
triggers, and whether a reboot is needed). Pass `--dry-run` to preview only or
`--yes` to skip confirmation in scripts, and restart already-open interactive
apps so they pick up updated binaries. Installing a package that excludes an
installed automatic dependency, or that one excludes, replaces it: the plan
lists the removal. A conflict with a package you requested yourself fails
instead; `cps mark automatic` it first to let it go.

`cps upgrade` and `upgrade --check` refresh all configured mirrors before
planning, whereas `cps install` reuses `image.kdl` mirrors refreshed within the
last hour and skips URL-added publishers (`--no-refresh` plans strictly from
cached catalogs). On a
[profile image](profiles.md#images-that-follow-a-signed-release-profile),
`cps install` keeps the signed publishers at the release the image applied,
and only `cps upgrade` moves them to a newer release. A mirror refresh failure
stops the upgrade unless an optional
publisher's [refresh policy](publishers.md#refresh-policy-for-mirror-publishers)
allows deferral; pass `--base-only` to upgrade only distribution publishers
(see [cps-upgrade(1)](../reference/man/cps-upgrade.1)).

## Check updates and diagnose held packages

Check for updates in a script or monitoring job without modifying the system:

```sh
sudo cps upgrade --check --json
sudo cps upgrade --check --explain library/libdisplay
```

Progress goes to stderr and the JSON report goes to stdout (see
[JSON output](../reference/json.md)). Exit status `0` means up to date (or
deferred by a phased rollout or refresh policy), `3` means actionable updates
are ready, and `1` means the upgrade is blocked (including when packages are
held back and nothing else can advance; see
[exit statuses](../reference/exit-status.md)). Pass `--explain PACKAGE` to see
why an upgrade held a package back.

<details markdown="1">
<summary>Key fields in <code>upgrade --check --json</code></summary>

- `status`: `up_to_date`, `updates_available`, `deferred`, or `blocked`.
- `changes`, `advisories`, `phased_update`: Planned changes, matching profile advisories, and phased rollout cohort details.
- `held_back` and `blockers`: Newer versions that could not be selected (with freeze reasons) and errors blocking a plan.
- `deferred_publishers`, `publisher_freshness`, `reboot_required`, `reboot_reason`, `staged_trial`: Mirror freshness/deferral state, reboot requirement, and the matching auto-staged trial ID when the planned upgrade is already staged.
- `payloads_cached` and `download_bytes`: When `status` is `updates_available`, whether every required payload is already verified in local publisher caches and how many payload bytes remain to download.

</details>

## Live-only and unattended upgrades

To apply only updates that can land live on `/` without staging a trial,
pre-fetch verified payloads ahead of time, or run unattended upgrades that keep
a replaceable trial ready for zero-delay reboots:

```sh
sudo cps upgrade --check --live-only
sudo cps upgrade --live-only
sudo cps upgrade --fetch-only
sudo cps upgrade --unattended
sudo cps upgrade --unattended --no-stage
```

- `--live-only` holds back any package (and anything depending on it) that would
  require staging for reboot. On a host following a signed release profile, the
  profile still moves as one unit: if the new profile requires a reboot, the
  base profile stays pinned while compatible local packages still upgrade live.
  With `--check --live-only`, updates skipped solely because they require a
  reboot report `deferred` (exit `0`) rather than `blocked`.
- `--fetch-only` plans the upgrade and downloads verified payloads into the
  shared repository cache without modifying `/` or creating a trial. On a
  running system, `--fetch-only` and `--unattended` (`fetch-only`,
  `live-and-fetch`, or `--no-stage`) also record a world-readable summary at
  `/var/lib/cps/prefetched-upgrade.json` so unprivileged `cps status` (and
  `cps status --json`) can report that a pre-fetched upgrade is ready to apply;
  the summary clears automatically once applied, staged, superseded, or stale
  against the committed revision.
- `--unattended` follows the optional `unattended-upgrade` block in
  `/etc/cps/image.kdl` (defaulting to `mode "stage"`): it applies live-safe
  updates immediately, then auto-stages any remaining reboot-requiring upgrade
  into a **replaceable auto-staged trial** (pass `--no-stage` to override
  `stage` mode and pre-fetch payloads without creating a trial). If a manual
  trial or non-running boot selection is pending, `--unattended` skips cleanly.
  If an auto-staged trial is already pending, `--unattended` compares plans
  against it: an identical plan is a no-op, newer staged updates replace the
  trial, and new live updates discard the trial, land live on `/`, and re-stage
  from the updated root. Enable `cps-upgrade.timer` to run it daily.

Unlike manually staged trials, a pending auto-staged trial yields to everyday
live commands (`install`, `remove`, `freeze`, `upgrade --live-only`, publisher
edits): CPS prints a notice, discards the stale auto-staged trial, applies the
live change to `/`, and resets `cps-restage.timer` so `cps-restage.service`
re-stages from cached catalogs after a 5-minute quiet window. `cps upgrade
--check` also plans against `/` while an auto-staged trial is pending and
reports up to date (exit `0`) with `staged_trial` when the planned upgrade
already matches the pending trial.

### Configure unattended upgrades

Add an optional `unattended-upgrade` block to `/etc/cps/image.kdl` to tailor
`cps upgrade --unattended` (and `cps-upgrade.service` / `cps-restage.service`)
per host:

```kdl
unattended-upgrade {
    mode "stage"                 // "fetch-only" | "live-only" | "live-and-fetch" | "stage"
    base-only #false             // restrict to distribution publishers
    advisories-only #false       // only upgrade when a signed profile advisory matches
    exclude "database/*"         // skip matching packages during unattended runs
    autoremove #false            // run live-safe autoremove after live upgrades
    reboot "never"               // "never" | "reboot" | "handover" (requires mode "stage")
    reboot-window "02:00-05:00"  // local-time window for automatic reboot or handover
    reboot-with-users #false     // defer automatic reboot while interactive sessions are active
    only-on-ac-power #false      // skip unattended runs on battery power
}
```

| Setting | Default | Meaning |
| --- | --- | --- |
| `mode` | `"stage"` | `"fetch-only"` downloads verified payloads only; `"live-only"` applies live-safe updates only; `"live-and-fetch"` applies live updates and pre-fetches staged payloads; `"stage"` applies live updates and auto-stages remaining reboot upgrades. |
| `base-only` | `#false` | Upgrade only distribution publishers (same as `--base-only`). |
| `advisories-only` | `#false` | Skip the unattended run unless a signed `ReleaseAdvisory` on the image's release profile affects an installed package. |
| `exclude` | None | Repeatable exact package name or `prefix/*` pattern held back during unattended upgrades and autoremove. Signed release profiles stay atomic: excluding a package changed by a profile holds the profile rather than splitting it. |
| `autoremove` | `#false` | Run live-safe `autoremove` after live updates (skipped in `fetch-only` mode or when removal would require a reboot). |
| `reboot` | `"never"` | With `mode "stage"`, automatically trigger a systemd `reboot` or KHO `handover` when an auto-staged trial is ready. |
| `reboot-window` | None | Daily local-time `HH:MM-HH:MM` interval (may cross midnight, e.g. `"23:00-04:00"`) during which automatic reboot or handover may proceed. |
| `reboot-with-users` | `#false` | When `#false`, defer automatic reboot or handover while `systemd-logind` reports active interactive user sessions. |
| `only-on-ac-power` | `#false` | Skip the unattended run when the host is running on battery power. |

Explicit CLI flags (`--base-only`, `--no-stage`, `--dry-run`, `--no-refresh`,
`--no-recommends`, `--force-rollout`) override `image.kdl` defaults. Timer
scheduling (`OnCalendar`, `RandomizedDelaySec`) stays in `cps-upgrade.timer`
via standard systemd drop-ins.

### Let an external scheduler own upgrades

An administrator, CI job, or fleet scheduler can decide when a host upgrades
and reboots while CPS still applies the `unattended-upgrade` policy. Two units
start upgrades on their own: `cps-upgrade.timer`, when enabled, and
`cps-restage.timer`, which CPS starts itself after a live change discards an
auto-staged trial. Turn both off, and keep `reboot "never"` (the default) so
CPS never reboots or hands over by itself:

```sh
sudo systemctl disable --now cps-upgrade.timer
sudo systemctl mask --now cps-restage.timer
```

The scheduler then runs the same steps on its own timing:

```sh
sudo cps upgrade --check --json   # exit 3: updates are ready
sudo cps upgrade --unattended     # or: sudo systemctl start cps-upgrade.service
sudo systemctl reboot             # or: sudo cps boot handover
```

With `cps-restage.timer` masked, a live change that discards an auto-staged
trial cannot schedule a re-stage: CPS drops the request and prints
`The next unattended upgrade will re-stage it.` Nothing upgrades until the
scheduler runs `cps upgrade --unattended` again. Manual commands work as
before. To keep a staged upgrade that live changes cannot discard, stage it
with `sudo cps upgrade --yes` instead: a manual trial blocks live changes
until the reboot or `sudo cps boot discard-trial`.

## Remove packages and select publishers

Removing software works offline from your installed database using the same
preview and staging rules as `install`:

```sh
sudo cps remove --dry-run apps/htop
sudo cps remove apps/htop
sudo cps autoremove
```

`remove` refuses to uninstall anything still needed by another package;
`autoremove` drops unused automatic dependencies outside your explicit requests
and signed release profile. When multiple publishers offer a new package,
interactive `install` asks which one to pick (`--yes` and `--dry-run` follow
publisher order, or qualify explicitly like `cps://canopa/apps/htop` or
`apps/htop@1.0.0-0`; see
[package selectors](queries.md#package-selectors-and-versions)). Installed
packages stay with their publisher until an install names another one, as in
`sudo cps install cps://extras/apps/htop`.

## Freeze packages and change settings

Hold a package at its current version while waiting on a fix or testing a
driver, list active freezes, and lift them later:

```sh
sudo cps freeze --reason "Wait for the driver update" library/libdisplay
cps list --frozen
sudo cps unfreeze library/libdisplay
```

`freeze`, `unfreeze`, and `mark` update recorded state immediately without a
backup snapshot. `facet set` and `mediator set` follow the same
live-or-staged rules as `install` (pass `--stage` to force a trial reboot).
`config resolve` changes one file in place. See
[Configure an image](configuration.md).

Local edits under `/etc` do not run the [triggers](../maintainer/triggers.md)
that read them. After changing such a file, for example a dracut drop-in or
`/etc/crypttab`, find the trigger with `cps trigger list` and run it; an
initramfs it regenerates is staged for the next boot:

```sh
cps trigger list
sudo cps trigger run system/dracut:initramfs
```

## How live changes apply

When an update applies directly to `/`, CPS stops services whose unit files are
being removed, writes new files in [dependency order](images.md#write-order) so
libraries land before the binaries that load them, swaps directory-to-symlink
transitions atomically, runs matching [triggers](images.md#triggers), reloads
systemd when units change, and restarts affected services. Mutating commands
take turns automatically via an image lock, and because CPS tracks unchanged
files by [fingerprint](images.md#unchanged-files-are-not-hashed-again), update
time scales with what changed rather than system size.

Before every live change, CPS snapshots your running root into a rollback boot
environment titled `Canopa backup` without changing what boots next. If a live
update causes trouble, switch back and reboot:

```sh
sudo cps boot rollback
sudo systemctl reboot
```

Backups count toward your
[retention policy](../setups/btrfs.md#retention-and-pruning) and use ESP space;
set `live-backup=#false` in `boot-btrfs` to disable them (see
[Backups before live changes](../setups/btrfs.md#backups-before-live-changes)).

## Stage changes for the next boot

Whenever a change touches the kernel, initramfs, bootloader, systemd, dynamic
loaders, a package marked
[`requires-reboot`](../maintainer/manifests.md#require-a-trial-boot), or a
boot-path trigger, CPS leaves `/` untouched. It clones your running root into a
fresh Btrfs snapshot, applies the update there, and selects it as a **trial**
for the next reboot while keeping your current root as the fallback.

Force staging on any ordinary `install`, `upgrade`, `remove`, or `autoremove`
with `--stage`:

```sh
sudo cps install --stage --yes apps/htop
sudo cps upgrade --stage --dry-run
```

While a manually staged trial is waiting for reboot, package commands refuse to
change `/` so roots never diverge. Reboot cleanly to test and bless the trial,
or cancel it with `sudo cps boot discard-trial`. Auto-staged trials created by
`cps upgrade --unattended` yield automatically to subsequent live changes or
newer upgrades instead of blocking them.

### Local changes before the reboot

Because a staged trial is snapshotted at staging time, edits you make in `/etc`
afterward (like changing a password or adding a user) are not in the trial yet.
On a clean `systemctl reboot`, `cps-finalize-trial.service` runs a three-way
merge between your running `/etc`, the trial's `/etc`, and `/etc` as it looked
at staging time. Running-only edits carry straight over, account files merge
record by record, and preserved configs edited on both sides keep your local
file while queuing a
[pending configuration update](configuration.md#reviewing-configuration-updates).

After booting into the trial, check whether any conflicting files were set
aside as `saved local` (and inspect the merge log with
`journalctl -b -1 -u cps-finalize-trial`):

```sh
sudo cps config list
sudo cps config diff /etc/hostname
```

An ungraceful reboot (power cut or `reboot --force`) skips the shutdown merge;
the trial then fails its health check and falls back to your previous root with
your `/etc` changes intact (see
[Merging /etc at shutdown](../setups/btrfs.md#merging-etc-at-shutdown)).

### Switch to a staged kernel with handover

On an x86-64 server configured with Linux Kexec Handover (KHO) and the Live
Update Orchestrator (LUO), you can kexec directly into a staged upgrade without
going through firmware:

```sh
sudo cps upgrade --stage --yes
sudo cps boot handover
```

Handover still restarts userspace, interrupting ordinary workloads and dropping
open TCP connections (cooperating services can preserve supported state such as
a `memfd` via systemd's FD store). Both kernels need `kho=on` and
`liveupdate=on`, systemd 261+, a staged initramfs, and, under the
`lockdown=integrity` that signed UKIs default to, a PE-signed `vmlinuz`; after kexec,
`cps-handover-bless.service` promotes the root once health checks pass (see
[cps-boot(1)](../reference/man/cps-boot.1)). When a fix is available as a
livepatch, use livepatching instead to keep workloads running in place.

Handover is not measured: `kexec` does not reset the TPM, so the new kernel
runs with the old boot's PCR 11 and cannot unseal TPM-bound storage. CPS
refuses handover on hosts with a PCR key and to a trial whose UKI carries a
[signed PCR policy](../setups/btrfs.md#measured-boot-and-tpm-bound-unlock).

### Apply a livepatch

When a kernel fix ships as a livepatch package, you can patch the running
kernel without rebooting or restarting services:

```sh
cps kernel livepatch status
sudo cps install --yes livepatch/server-2026-01
sudo cps kernel livepatch apply-package livepatch/server-2026-01
cps kernel livepatch status
```

`apply-package` takes a bare package name on a clean image and verifies the
running kernel's build ID, module digest, signature enforcement, and catalog
admission before loading. Installing and activating are separate steps, so
re-activate after a reboot if the running kernel still needs the patch.

To decide what to activate, for example from a scheduler after each boot, run
`cps kernel livepatch candidates --json`. It makes the same checks without
loading anything and lists the installed modules for the running build with
their state (`installed`, `loaded`, or `active`). When its `status` is
`pending`, apply each package in `order`; `active` means every module in the
set is enabled and matches its installed bytes. Two installed patches for the
same build need a `require` between them to set their order, or the report is
`ambiguous` (see [Livepatch candidates](../reference/json.md#livepatch-candidates)).

Undo an active patch with `sudo cps kernel livepatch disable MODULE` (see
[cps-kernel(1)](../reference/man/cps-kernel.1) and
[Build and publish a kernel livepatch](../publisher/publishing.md#build-and-publish-a-kernel-livepatch)).

## Recover an interrupted change

If a live update stops before committing (power cut, crash, or failing trigger
or service), `cps status` reports the pending transaction and other package
commands pause until you resolve it. Normally, fix the cause and finish with
`sudo cps resume` (add `--repair` if managed files differ; local edits to
preserved configs are kept).

To undo the change instead, run `sudo cps abort` (omit `--root` on a live
transaction). The replaced files stay staged until the commit, so this needs
no network; `--fetch` downloads payloads only if a staged copy is gone. Once an
abort starts, it only moves backward — re-run `sudo cps abort` if interrupted —
rolling back files, re-running triggers, and restoring affected services. See
the [recovery table](images.md#choose-a-recovery-command) and
[Abort a transaction](images.md#abort-a-transaction).

## Follow a saved plan

To review an exact upgrade ahead of time, download its payloads early, and
apply it during a maintenance window, save the plan with `--save-plan`:

```sh
sudo cps upgrade --dry-run --save-plan upgrade.json
sudo cps fetch upgrade.json
sudo cps apply upgrade.json
```

The plan records whether it runs live, as a staged trial, or as a recovery
root. You can pre-check cached payloads with `cps apply --dry-run upgrade.json`
and inspect a plan's phase with `cps status --plan upgrade.json` (`--json` and
`--validate` supported). `cps apply` refuses stale plans created before another
change to `/` or a live plan that now requires a reboot (see
[cps-apply(1)](../reference/man/cps-apply.1) and
[cps-status(1)](../reference/man/cps-status.1)).

### Prepare a trial without selecting it

A staged plan normally becomes a trial selected for the next boot, so any
restart activates it. To do the slow work first and choose the reboot later,
for example before draining a server, stage the plan without selecting it:

```sh
sudo cps apply --no-select upgrade.json
cps status --plan upgrade.json --json
sudo cps boot activate --prepared PLAN_ID --dry-run
sudo cps boot activate --prepared PLAN_ID
```

`--no-select` snapshots, applies, and verifies the trial, then prints its boot
entry ID and the plan ID. The plan ID is also `plan_id` in
`cps status --plan PLAN --json`, whose `phase` is `prepared_for_boot` until the
trial is selected and `staged_for_boot` after. Nothing changes on the EFI
system partition until then, so a restart boots the current system.

`boot activate --prepared` checks the trial again, registers it, and selects it
for the next boot. `--dry-run` runs the same checks without selecting it and
prints the package changes (`--json` gives the shape of `boot activate
--dry-run`). Selection is refused when the running image or its revision
changed after staging, for example after a live change, or when the staged root
fails verification; prepare the plan again in that case.

Cancel a prepared trial with `sudo cps boot discard-trial --prepared PLAN_ID`.
It removes only that trial, never another one, and leaves the boot selection
unchanged. After an interrupted `--no-select`, selection, or cancellation,
running it again finishes the cleanup. It refuses once the trial is selected;
use plain `cps boot discard-trial` then.

## Repair, restore defaults, and verify

Check your system offline against its signed manifests, restore damaged package
files, or reset an edited config file to its packaged default:

```sh
sudo cps verify --quick
sudo cps verify
sudo cps repair --dry-run
sudo cps revert /etc/example.conf
```

`cps verify --quick` checks recorded fingerprints and the `/etc` merge marker;
omit `--quick` to rehash every managed file. Both accept `--json` and exit with
status `3` when problems are found (see
[Verify an image](images.md#verify-an-image-and-locate-its-state) and
[exit statuses](../reference/exit-status.md)).

`cps repair` restores damaged managed files from verified digests (narrow with
package names or `--path`). Pass `--stage` to build a separate recovery root
without changing boot selection — CPS does this automatically whenever a repair
or revert touches boot-sensitive files. `cps revert /etc/example.conf` restores
that config file's packaged default and clears any pending vendor proposal.

## Rebuild or customize a package

`cps rebuild` builds a package again from the recipe and sources its publisher
archived, with the same toolchain, and compares every file with the signed
package:

```sh
sudo cps rebuild apps/htop
```

It reports `matches`, or `differs` with the first difference (exit status 3).
Without a version, it checks the installed one. The publisher must
[archive its build inputs](../publisher/rebuilds.md#archive-build-inputs) and
still serve the [toolchain catalog](../publisher/rebuilds.md#keep-older-toolchains-available)
the package was built with.

To change how a package is built, edit its recipe and install the result:

```sh
sudo cps rebuild --edit --install apps/htop
```

This opens the newest published recipe and its manifests in your editor
(`$SUDO_EDITOR`, `$VISUAL`, or `$EDITOR`). CPS then builds it with your
publishers' current toolchains and previews the change like any other install.
Put new patches and sources next to the recipe, in `/var/lib/cps/rebuild`; CPS
fills in their sizes and digests.

The result belongs to the publisher `local`, which only this machine trusts, so
you can query, verify, repair, and remove it as usual. Its version adds a build
number, as in `3.4.1-0.1`. `cps upgrade` keeps your build, and tells you when
the original publisher has a newer version:

- Run `cps rebuild --edit --install` again to apply your edits. CPS says when
  your recipe starts from an older version; delete its directory to start again
  from the new one.
- Run `sudo cps install cps://canopa/apps/htop` to return to the published
  package.

CPS refuses to replace packages that your signed release profile includes, and
packages that another one requires at an exact version.

Builds run in a sandbox as the unprivileged `cps-build` account. Sources and
toolchains stay in `/var/cache/cps/rebuild`, which you can delete.

## Install a package's build dependencies

To compile or hack on a published package locally, install the `toolchain`
dependencies from its recipe without installing the package itself:

```sh
sudo cps install --build-deps apps/htop
sudo cps install --build-deps --dry-run cps://canopa/apps/htop@1.0.0-0
cps install --root build-image --build-deps --yes apps/htop apps/other
```

CPS verifies the publisher's
[archived build inputs](../publisher/rebuilds.md#archive-build-inputs) and
build attestation, then installs the recipe's toolchain requests as explicit
packages against your current catalogs, freezes, facets, and policies (leaving
out the recipe's [build environment](../maintainer/builds.md#the-build-environment)
and any absent bootstrap requests; cannot be combined with `--exact`,
`--profile`, or `--lock`; see
[cps-install(1)](../reference/man/cps-install.1)). To reproduce a historical
build environment verbatim, use
[`cps develop`](../maintainer/builds.md#debugging-a-recipe-in-its-build-environment)
instead.
