#!/bin/sh
# Invoked by boot-capture-vm.sh from the running systemd guest.
set -eu
bb=/bin/busybox
export PATH=/usr/bin:/bin
trap 'echo "CPS_VM_SYSTEM: failed"; $bb poweroff -f' EXIT

# Boot environments without the backups that each live change adds.
environments() {
    cps boot list --esp /efi | $bb grep -vF 'Canopa backup'
}

# The boot loader configuration, entries, and boot files on the ESP.
esp_state() {
    find /efi/loader /efi/EFI -type f -exec sha256sum '{}' +
}

plan_id() {
    cps status --json --plan "$1" | $bb sed -n 's/^ *"plan_id": "\([0-9a-f]*\)",$/\1/p'
}

newest_backup() {
    cps boot list --esp /efi | $bb awk -F '\t' '$5 ~ /^Canopa backup/ { print $3; exit }'
}

verify_service() {
    attempts=0
    until [ -f /run/cps-demo-version ] && [ "$($bb cat /run/cps-demo-version)" = "$1" ]; do
        attempts=$((attempts + 1))
        test "$attempts" -lt 100
        $bb sleep 0.1
    done
    systemctl is-active --quiet cps-demo.service
}

version=$($bb cat /etc/cps-capture-version)
if [ -f /etc/cps-vm-handover ]; then
    if $bb grep -q cps.handover= /proc/cmdline; then
        test "$version" = 2.0.0-0
        test "$($bb cat /proc/sys/kernel/random/boot_id)" != "$($bb cat /volume/@captures/handover-boot-id)"
        test "$($bb cat /etc/cps-vm-after-staging)" = 'edited after staging'
        echo 'CPS_VM_HANDOVER: booted the staged root through kexec'
        echo 'CPS_VM_SYSTEM: /etc edits made after staging reached the trial'
        if [ "$($bb cat /etc/cps-vm-handover)" = health-fail ]; then
            attempts=0
            until systemctl is-failed --quiet cps-boot-health.service; do
                attempts=$((attempts + 1))
                test "$attempts" -lt 100
                $bb sleep 0.1
            done
            if cps boot bless; then exit 1; fi
            : > /volume/@captures/handover-failed
        else
            systemctl start cps-vm-handover-workload.service
            systemctl start cps-handover-bless.service
            systemctl is-active --quiet cps-boot-health.service
            cps status --json --plan /volume/@captures/handover-plan.json | $bb grep -F '"phase": "booted_known_good"'
            : > /volume/@captures/handover-blessed
        fi
        $bb sync
        exec $bb reboot -f
    fi
    if [ -f /volume/@captures/handover-failed ]; then
        test "$version" = 1.0.0-0
        echo 'CPS_VM_HANDOVER: firmware booted the fallback after failed health'
        exec $bb poweroff -f
    fi
    if [ -f /volume/@captures/handover-blessed ]; then
        test "$version" = 2.0.0-0
        systemctl start boot-complete.target
        echo 'CPS_VM_HANDOVER: healthy trial promoted and selected by firmware'
        exec $bb poweroff -f
    fi
    test "$version" = 1.0.0-0
    if [ "$($bb cat /etc/cps-vm-handover)" = success ]; then
        systemctl start cps-vm-handover-workload.service
        test "$(systemctl show -p NFileDescriptorStore --value cps-vm-handover-workload.service)" = 1
    fi
    $bb cp /repository/catalog-base-upgrade /repository/current
    cps upgrade --stage --yes --save-plan /volume/@captures/handover-plan.json
    printf 'edited after staging\n' > /etc/cps-vm-after-staging
    $bb cat /proc/sys/kernel/random/boot_id > /volume/@captures/handover-boot-id
    $bb sync
    exec cps boot handover
fi
if [ "$version" = 2.0.0-0 ]; then
    if [ -f /etc/cps-btrfs-trial-kernel ]; then
        test "$($bb uname -r)" = "$($bb cat /etc/cps-btrfs-trial-kernel)"
        echo "CPS_VM_BTRFS_KERNEL: trial $($bb uname -r)"
    fi
    test "$(cps-demo)" = 2.0.0-0
    cps verify --root /
    systemctl is-active --quiet cps-boot-health.service
    systemctl is-active --quiet systemd-bless-boot.service
    # The shutdown merge carried edits made after staging into the trial.
    test "$($bb cat /etc/cps-vm-after-staging)" = 'edited after staging'
    $bb grep -Fx 'alice:x:1000:1000::/home/alice:/bin/sh' /etc/passwd
    test ! -e /run/cps/finalize-trial
    echo 'CPS_VM_SYSTEM: /etc edits made after staging reached the trial'
    progress=$(cps status --json --plan /volume/@captures/upgrade.json)
    printf '%s\n' "$progress" | $bb grep -F '"phase": "booted_known_good"'
    printf '%s\n' "$progress" | $bb grep -F "$($bb cat /volume/@captures/upgrade-plan-id)"
    echo 'CPS_VM_SYSTEM: staged upgrade booted with the live package'
    loader_before=$($bb sha256sum /efi/loader/loader.conf)
    cps boot rollback --esp /efi --btrfs-volume /volume --dry-run > /run/cps-rollback-preview
    $bb grep -F 'Would select cps-' /run/cps-rollback-preview
    $bb grep -F 'test/live-root:' /run/cps-rollback-preview
    test "$($bb sha256sum /efi/loader/loader.conf)" = "$loader_before"
    current=$($bb cat /run/cps-vm-id)
    cps boot create before-maintenance
    if cps boot create before-maintenance > /run/rejected 2>&1; then exit 1; fi
    $bb grep -F 'already in use' /run/rejected
    listing=$(cps boot list)
    printf '%s\n' "$listing" | $bb awk -F '\t' -v current="$current" '
        $1 == "*" && $3 == current { current_selected=1 }
        $1 == "-" && $2 == "known-good" && $6 == "before-maintenance" { copy_inactive=1 }
        END { exit !(current_selected && copy_inactive) }
    '
    cps boot rename before-maintenance checkpoint
    cps boot create before-maintenance
    cps boot destroy before-maintenance
    inspection=/run/cps-inspect/checkpoint
    $bb mkdir -p "$inspection"
    cps boot mount checkpoint "$inspection"
    test "$($bb cat "$inspection/etc/cps-capture-version")" = 2.0.0-0
    if $bb touch "$inspection/etc/write-test" > /run/rejected 2>&1; then exit 1; fi
    $bb grep -F 'Read-only file system' /run/rejected
    if cps boot destroy --dry-run checkpoint > /run/rejected 2>&1; then exit 1; fi
    $bb grep -F 'mounted Btrfs root' /run/rejected
    if cps boot unmount "$current" "$inspection" > /run/rejected 2>&1; then exit 1; fi
    cps boot unmount checkpoint "$inspection"
    test ! -e "$inspection/etc"
    cps boot activate checkpoint
    cps boot list | $bb awk -F '\t' '$1 == "*" && $6 == "checkpoint" { found=1 } END { exit !found }'
    cps boot activate "$current"
    cps boot destroy --dry-run checkpoint
    cps boot destroy checkpoint
    echo 'CPS_VM_SYSTEM: managed named boot environments by name and ID'
    cps boot rollback --esp /efi --btrfs-volume /volume
    $bb sync
    exec $bb reboot -f
fi
test "$version" = 1.0.0-0
if [ -f /volume/@captures/cli-autoremove ]; then
    test ! -e /usr/bin/cps-demo
    test ! -e /usr/bin/cps-demo-service
    test -e /volume/@/usr/bin/cps-demo-service
    cps verify --root /
    systemctl is-active --quiet systemd-bless-boot.service
    echo 'CPS_VM_SYSTEM: staged autoremove booted with the dependency removed'
    $bb cp /repository/catalog-2.0.0-0 /repository/current
    $bb sed -i '/^stage-package "test\/cps-demo-service"$/d' /etc/cps/image.kdl
    cps install --no-refresh --dry-run test/cps-demo | $bb grep -Fx 'Changes will take effect on the running system.'
    cps install --no-refresh --stage --yes test/cps-demo
    test ! -e /usr/bin/cps-demo
    test ! -e /usr/bin/cps-demo-service
    cps status | $bb grep -F 'Reboot pending into '
    echo 'CPS_VM_SYSTEM: forced install staged without changing the running root'
    $bb sync
    exec $bb poweroff -f
fi
if [ -f /etc/cps-btrfs-base-kernel ]; then
    test "$($bb uname -r)" = "$($bb cat /etc/cps-btrfs-base-kernel)"
    echo "CPS_VM_BTRFS_KERNEL: previous $($bb uname -r)"
fi
if [ -f /volume/@captures/cli-upgrade ] && [ -f /volume/@captures/backup-rollback ] &&
    [ ! -f /volume/@captures/backup-booted ]; then
    # Running the backup taken before the live removal.
    test "$($bb cat /run/cps-vm-id)" = "$($bb cat /volume/@captures/backup-rollback)"
    test "$(cps-demo)" = 2.0.0-0
    btrfs property get / ro | $bb grep -Fx 'ro=false'
    cps verify --root /
    cps status | $bb grep -Fx 'No reboot pending.'
    echo 'CPS_VM_SYSTEM: booted the backup taken before a live removal'
    : > /volume/@captures/backup-booted
    cps boot activate --esp /efi --btrfs-volume /volume "$($bb cat /volume/@captures/main-id)"
    $bb sync
    exec $bb reboot -f
fi
if [ -f /volume/@captures/backup-booted ]; then
    test "$($bb cat /run/cps-vm-id)" = "$($bb cat /volume/@captures/main-id)"
    test ! -e /usr/bin/cps-demo
    test -e /usr/bin/cps-demo-service
    $bb mv /repository/current /repository/offline-current
    printf '%s\n' 'mirror "test" root="missing-tuf-root.json" metadata="file:///missing/metadata/" targets="file:///missing/targets/"' >> /etc/cps/image.kdl
    before=$(environments)
    printf '%s\n' 'stage-package "test/cps-demo-service"' >> /etc/cps/image.kdl
    cps autoremove --dry-run | $bb grep -Fx 'A reboot will be required because test/cps-demo-service is configured for staged changes.'
    test "$(environments)" = "$before"
    cps autoremove --yes
    test -e /usr/bin/cps-demo-service
    cps status | $bb grep -F 'Reboot pending into '
    : > /volume/@captures/cli-autoremove
    # A forced reboot skips the merge at shutdown, and a trial that needs
    # it is never blessed, so merge /etc by hand first.
    cps boot finalize-trial
    $bb sync
    exec $bb reboot -f
fi
if [ -f /volume/@captures/cli-upgrade ]; then
    test "$(cps-demo)" = 2.0.0-0
    cps verify --root /
    cps status | $bb grep -Fx 'No reboot pending.'
    cps status --json --plan /volume/@captures/upgrade.json | $bb grep -F '"phase": "inactive_boot_environment"'
    echo 'CPS_VM_SYSTEM: rolled back to the base with the live package'

    # Removals must use installed state even when a configured mirror is unavailable.
    $bb cp /etc/cps/image.kdl /run/cps-image.kdl
    $bb mv /repository/current /repository/offline-current
    printf '%s\n' 'mirror "test" root="missing-tuf-root.json" metadata="file:///missing/metadata/" targets="file:///missing/targets/"' >> /etc/cps/image.kdl
    before=$(environments)
    test "$(cps autoremove --dry-run)" = 'Nothing to do.'
    if cps remove --dry-run test/cps-demo-service > /run/rejected 2>&1; then exit 1; fi
    $bb grep -F 'removal would break installed dependencies' /run/rejected
    demo_package=test/cps-demo
    if [ -f /etc/cps-btrfs-trial-kernel ]; then demo_package=cps://test/test/cps-demo; fi
    cps remove --dry-run test/cps-demo | $bb grep -Fx "Remove $demo_package 2.0.0-0"
    if cps remove test/cps-demo </dev/null > /run/rejected 2>&1; then exit 1; fi
    $bb grep -F 'use --yes to confirm' /run/rejected
    test "$(cps-demo)" = 2.0.0-0
    cps remove --yes test/cps-demo
    test ! -e /usr/bin/cps-demo
    test -e /usr/bin/cps-demo-service
    test "$(environments)" = "$before"

    # The live removal left a backup with the package. Boot it, then return.
    backup=$(newest_backup)
    test -n "$backup"
    found=false
    for directory in /volume/@captures/backup-*/root; do
        # Registered backups are writable, so the boot menu can start them.
        btrfs property get "$directory" ro | $bb grep -Fx 'ro=false'
        found=true
    done
    test "$found" = true
    cps boot list --esp /efi | $bb grep -F "$backup" | $bb grep -F 'known-good'
    if cps boot list --esp /efi | $bb grep -F "$backup" | $bb grep -q '^\*'; then exit 1; fi
    $bb cat /run/cps-vm-id > /volume/@captures/main-id
    printf '%s\n' "$backup" > /volume/@captures/backup-rollback
    # Undo the configuration edits on this root; the autoremove phase repeats them.
    $bb cp /run/cps-image.kdl /etc/cps/image.kdl
    $bb mv /repository/offline-current /repository/current
    cps boot rollback --esp /efi --btrfs-volume /volume > /run/cps-rollback
    $bb grep -Fx "Selected $backup for the next boot" /run/cps-rollback
    $bb grep -E '^  remove \(revision [0-9]+, 1 package\)$' /run/cps-rollback
    echo 'CPS_VM_SYSTEM: removed a package live after saving a backup environment'
    $bb sync
    exec $bb reboot -f
fi

if [ ! -f /volume/@captures/live-upgrade.json ]; then
    $bb cp /repository/catalog-1.0.0-0 /repository/current
    cps search cps-demo | $bb grep -F 'test/cps-demo@'
    before=$(environments)
    cps install --dry-run test/cps-demo
    cps install --stage --dry-run test/cps-demo | $bb grep -Fx 'A reboot will be required because --stage was requested.'
    test "$(environments)" = "$before"
    test ! -e /usr/bin/cps-demo
    cps install --yes --save-plan /run/cps-install.json test/cps-demo
    cps status --json --plan /run/cps-install.json | $bb grep -F '"phase": "applied"'
    test "$(cps-demo)" = 1.0.0-0
    test "$(environments)" = "$before"
    # The live install saved the previous root without selecting it.
    test -n "$(newest_backup)"
    $bb grep -Fx "default $($bb cat /volume/@captures/base-id).conf" /efi/loader/loader.conf
    test ! -e /run/cps/finalize-trial
    echo 'CPS_VM_SYSTEM: a live install saved a backup environment'
    systemctl start cps-demo.service
    verify_service 1.0.0-0
    printf 'damaged\n' > /usr/bin/cps-demo
    cps repair --dry-run --path /usr/bin/cps-demo | $bb grep -Fx 'Repair usr/bin/cps-demo'
    test "$($bb cat /usr/bin/cps-demo)" = damaged
    recovery=$(cps repair --yes --stage --save-plan /run/cps-repair.json --path /usr/bin/cps-demo)
    recovery=$(printf '%s\n' "$recovery" | $bb sed -n 's/^Prepared recovery root //p')
    test -n "$recovery"
    cps status --json --plan /run/cps-repair.json | $bb grep -F '"phase": "prepared_for_boot"'
    test "$($bb cat /usr/bin/cps-demo)" = damaged
    test "$("$recovery/usr/bin/cps-demo")" = 1.0.0-0
    cps verify --root "$recovery"
    btrfs subvolume delete "$recovery"
    $bb rmdir "${recovery%/root}"
    cps repair --yes --path /usr/bin/cps-demo
    test "$(cps-demo)" = 1.0.0-0
    test "$(environments)" = "$before"
    echo 'CPS_VM_SYSTEM: verified staged and live repair of a damaged running image'
    # Settings changes apply to the running system and need no backup.
    cps freeze --dry-run test/cps-demo | $bb grep -Fx 'Freeze test/cps-demo at 1.0.0-0'
    cps freeze --yes --reason 'Hold for the test' test/cps-demo
    cps list --frozen cps-demo | $bb grep -F 'test/cps-demo	1.0.0-0	Hold for the test'
    cps mark --yes automatic test/cps-demo
    cps list --intent cps-demo | $bb grep -F '	-	'
    cps mark --yes explicit test/cps-demo
    cps unfreeze --yes test/cps-demo
    test "$(cps list --frozen)" = "$(printf 'PACKAGE\tVERSION\tREASON')"
    test "$(environments)" = "$before"
    cps history --limit 4 | $bb grep -F '	freeze'
    echo 'CPS_VM_SYSTEM: froze, marked, and unfroze a package on the running system'
    report=$(cps upgrade --check --no-refresh --json)
    printf '%s\n' "$report" | $bb grep -F '"status": "up_to_date"'
    printf '%s\n' "$report" | $bb grep -F '"reboot_required": false'
    test "$(cps upgrade --stage --dry-run)" = 'Nothing to do.'

    printf 'local\n' > /etc/cps-demo.conf
    # An upgrade staged before the live install must not lose the new package.
    . /etc/cps-btrfs-boot
    if cps boot activate --root /volume/@captures/trial/root --btrfs-volume /volume \
        --esp /efi --root-partuuid "$root_uuid" > /run/rejected 2>&1; then exit 1; fi
    $bb grep -F 'base changed after staging' /run/rejected

    $bb cp /repository/catalog-2.0.0-0 /repository/current
    # A check that finds updates exits with 3.
    code=0
    report=$(cps upgrade --check --json) || code=$?
    test "$code" = 3
    printf '%s\n' "$report" | $bb grep -F '"status": "updates_available"'
    printf '%s\n' "$report" | $bb grep -F '"name": "test/cps-demo"'
    printf '%s\n' "$report" | $bb grep -F '"reboot_required": false'
    cps upgrade --stage --dry-run | $bb grep -Fx 'A reboot will be required because --stage was requested.'
    test "$(environments)" = "$before"
    test "$(cps-demo)" = 1.0.0-0
    cps upgrade --dry-run --save-plan /volume/@captures/live-upgrade.json
    $bb sync
    : > /run/cps-demo-fail
    if cps upgrade --yes > /run/rejected 2>&1; then exit 1; fi
    $bb grep -F 'live systemd restart failed' /run/rejected
    cps status --json --plan /volume/@captures/live-upgrade.json | $bb grep -F '"phase": "applying"'
    if systemctl is-active --quiet cps-demo.service; then exit 1; fi
    exec $bb reboot -nf
fi
before=$(environments)
cps resume
cps status --json --plan /volume/@captures/live-upgrade.json | $bb grep -F '"phase": "applied"'
echo 'CPS_VM_SYSTEM: resumed a failed live restart after reboot'
test "$(cps-demo)" = 2.0.0-0
verify_service 2.0.0-0
test "$(environments)" = "$before"
# The root was never staged, so only the backup can undo the live upgrade.
cps boot rollback --dry-run > /run/cps-rollback-preview
$bb grep -Fx "Would select $(newest_backup) for the next boot" /run/cps-rollback-preview
$bb grep -E '^  upgrade \(revision [0-9]+, 2 packages\)$' /run/cps-rollback-preview
test "$($bb grep -c '^  .*(revision ' /run/cps-rollback-preview)" = 1
echo 'CPS_VM_SYSTEM: a rollback undoes a live upgrade'

# The live upgrade kept the edited configuration. Review it in place.
cps status | $bb grep -Fx 'Configuration updates to review: 1. Run cps config list.'
cps config list | $bb grep -F 'etc/cps-demo.conf'
backup=$(newest_backup)
cps config resolve --yes --take vendor /etc/cps-demo.conf
test "$($bb cat /etc/cps-demo.conf)" = 2.0.0-0
test "$(newest_backup)" = "$backup"
if cps status | $bb grep -F 'Configuration updates to review'; then exit 1; fi
cps verify --root /
echo 'CPS_VM_SYSTEM: resolved a configuration update on the running system'

$bb cp /repository/catalog-base-upgrade /repository/current
code=0
report=$(cps upgrade --check --json) || code=$?
test "$code" = 3
printf '%s\n' "$report" | $bb grep -F '"reboot_required": true'
test "$(environments)" = "$before"
if [ -f /etc/cps-btrfs-trial-kernel ]; then
    cps upgrade --dry-run | $bb grep -F 'changes the boot kernel or initramfs'
else
    cps upgrade --dry-run | $bb grep -F 'test/live-root declares requires-reboot in its manifest'
fi
cps upgrade --dry-run --save-plan /volume/@captures/upgrade.json
cps status --json --plan /volume/@captures/upgrade.json | $bb grep -F '"phase": "planned"'
cps status --json --plan /volume/@captures/upgrade.json --validate | $bb grep -F '"phase": "payload_validated"'

# A prepared trial leaves the ESP, and so the next boot, as it was.
esp_before=$(esp_state)
cps apply --no-select /volume/@captures/upgrade.json | $bb grep -F 'Prepared trial '
cps status --json --plan /volume/@captures/upgrade.json | $bb grep -F '"phase": "prepared_for_boot"'
plan=$(plan_id /volume/@captures/upgrade.json)
test -n "$plan"
test -d "/volume/@captures/upgrade-$plan/root"
test "$(esp_state)" = "$esp_before"
test "$(environments)" = "$before"
test ! -e /run/cps/finalize-trial
cps status | $bb grep -Fx 'No reboot pending.'
cps boot activate --prepared "$plan" --dry-run | $bb grep -F 'Would select cps-'
test "$(esp_state)" = "$esp_before"
# A live change after preparing refuses the selection.
cps freeze --yes --reason 'Hold for the test' test/cps-demo
cps unfreeze --yes test/cps-demo
if cps boot activate --prepared "$plan" > /run/rejected 2>&1; then exit 1; fi
$bb grep -F 'running system changed after trial' /run/rejected
# Cancelling removes only the prepared root, and a repeat finds nothing.
esp_before=$(esp_state)
cps boot discard-trial --prepared "$plan" | $bb grep -F 'Cancelled prepared trial '
test ! -e "/volume/@captures/upgrade-$plan"
cps boot discard-trial --prepared "$plan" | $bb grep -Fx "No trial is prepared for plan $plan"
test "$(esp_state)" = "$esp_before"
test "$(environments)" = "$before"
# Prepare again and select by plan ID.
cps upgrade --dry-run --save-plan /volume/@captures/upgrade.json
cps apply --no-select /volume/@captures/upgrade.json
plan=$(plan_id /volume/@captures/upgrade.json)
cps boot activate --prepared "$plan" | $bb grep -F 'Selected cps-'
cps status --json --plan /volume/@captures/upgrade.json | $bb grep -F '"phase": "staged_for_boot"'
test -e /run/cps/finalize-trial
if cps boot discard-trial --prepared "$plan" > /run/rejected 2>&1; then exit 1; fi
$bb grep -F 'is selected for the next boot' /run/rejected
cps boot discard-trial | $bb grep -F 'Cancelled trial '
test "$(environments)" = "$before"
echo 'CPS_VM_SYSTEM: prepared, refused, cancelled, and selected a trial by plan ID'

cps upgrade --yes --save-plan /volume/@captures/upgrade.json
progress=$(cps status --json --plan /volume/@captures/upgrade.json)
printf '%s\n' "$progress" | $bb grep -F '"phase": "staged_for_boot"'
printf '%s\n' "$progress" | $bb sed -n 's/^ *"plan_id": "\([0-9a-f]*\)",$/\1/p' > /volume/@captures/upgrade-plan-id
test -s /volume/@captures/upgrade-plan-id
test "$($bb cat /etc/cps-capture-version)" = 1.0.0-0
cps status | $bb grep -F 'Reboot pending into '
code=0
report=$(cps upgrade --check --json) || code=$?
test "$code" = 1
printf '%s\n' "$report" | $bb grep -F '"status": "blocked"'
printf '%s\n' "$report" | $bb grep -F 'a trial is pending'
if cps install --yes test/cps-demo > /run/rejected 2>&1; then exit 1; fi
$bb grep -F 'a trial is pending' /run/rejected
: > /volume/@captures/cli-upgrade
echo 'CPS_VM_SYSTEM: installed and upgraded in place, then staged the base upgrade'
# Edits made after staging reach the trial through the merge at shutdown.
test -e /run/cps/finalize-trial
attempts=0
until systemctl is-active --quiet cps-finalize-trial.service; do
    attempts=$((attempts + 1))
    test "$attempts" -lt 100
    $bb sleep 0.1
done
printf 'edited after staging\n' > /etc/cps-vm-after-staging
printf 'alice:x:1000:1000::/home/alice:/bin/sh\n' >> /etc/passwd
$bb sync
exec systemctl reboot
