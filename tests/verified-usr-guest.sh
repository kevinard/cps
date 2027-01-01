#!/bin/sh
# PID 1 of every root that tests/verified-usr-vm.sh boots, started by systemd's
# initramfs. A step file on the shared /var drives the scenario across reboots.
# It stands in for systemd: it runs the health check and blesses a trial as
# systemd-bless-boot would.
bb=/usr/bin/busybox
exec </dev/console >/dev/console 2>&1
set -eu
trap '$bb sync; $bb poweroff -f' EXIT
export PATH=/usr/bin PYTHONDONTWRITEBYTECODE=1
mount -t tmpfs tmpfs /tmp
while read -r module name; do insmod "$module"; done < "/vm-modules/$($bb uname -r)/load"
mount -t vfat /dev/vda1 /efi
mount -t btrfs -o subvolid=5 /dev/vda2 /volume
mount -t btrfs -o subvol=@var /dev/vda2 /var
. /etc/cps-vm.env
data=/var/lib/cps-vm
step=$($bb cat $data/step)
report() { echo "CPS_VM_USR: $1"; }
reboot() {
    echo "$1" > $data/step
    $bb sync
    trap - EXIT
    umount /var /volume /efi
    exec $bb reboot -f
}
# Make the release of this catalog available.
release() { $bb cp "$data/catalog-$1" $data/repository/current; }
tool() { $bb cat /usr/share/cps-vm-tool; }
config() { $bb cat /etc/cps-vm-config; }
# FS_IOC_ENABLE_VERITY with SHA-256 and 4 KiB blocks, as an attacker with root
# could call it.
seal() {
    python3 -c 'import fcntl, struct, sys
fcntl.ioctl(open(sys.argv[1]), 0x40806685, struct.pack("<4I112x", 1, 1, 4096, 0))' "$1"
}
# Fail when a command that has to be refused succeeds.
refused() { if "$@"; then echo "not refused: $*"; exit 1; fi; }

if [ "$step" = setup ]; then
    sbctl create-keys
    sbctl enroll-keys --yes-this-might-brick-my-machine
    sbctl sign /efi/EFI/BOOT/BOOTX64.EFI
    cps image adopt --root /
    cps publisher set-repository --root / --repo test=$data/repository
    $bb chown 0:0 /volume/@environments
    $bb chmod 0755 /volume/@environments
    $bb mkdir -p /etc/cps
    $bb cp $data/repository/trust/1.json /etc/cps/test.trust.json
    $bb cat > /etc/cps/image.kdl <<CONFIG
schema-version 1 kind="image-config"
publisher "test" {
    repository "$data/repository"
    trust-root "test.trust.json"
}
boot-btrfs volume="/volume" environments="/volume/@environments" esp="/efi" root-partuuid="$root_uuid" initrd="boot/initrd" uki=#true verified-usr=#true options="$options"
CONFIG
    cps boot activate --known-good --uki --root /volume/@ --btrfs-volume /volume --esp /efi \
        --initrd boot/initrd --root-partuuid "$root_uuid" --options "$options"
    $bb rm -r /efi/EFI/Linux
    report 'registered the first environment'
    reboot first
fi

subvolume=$($bb awk '$5 == "/" { print $4 }' /proc/self/mountinfo)
beneath=/volume$subvolume
flags=$(tr ' ' '\n' < /proc/cmdline | $bb grep '^rootflags=')
entry=$($bb grep -lF " $flags " /efi/loader/entries/cps-*.conf)
bless() {
    case $entry in *+*) $bb mv "$entry" "${entry%%+*}.conf" ;; *) echo 'not a trial'; exit 1 ;; esac
}
verified() {
    $bb awk '$2 == "/usr" && $3 == "overlay" { found = 1 } END { exit !found }' /proc/mounts
    $bb grep -q "digest=" /proc/cmdline
    refused $bb touch /usr/share/new
    cps verify --quick --root /
    cps verify --root /
}

case $step in
    first)
        secure_boot=$($bb hexdump -v -e '1/1 "%u\n"' \
            /sys/firmware/efi/efivars/SecureBoot-8be4df61-93ca-11d2-aa0d-00e098032b8c | $bb sed -n 5p)
        test "$secure_boot" = 1
        release tool-2
        cps upgrade --stage --yes
        # cps-finalize-trial.service merges /etc into the trial at shutdown.
        cps boot finalize-trial
        report 'staged a verified trial under Secure Boot'
        reboot trial
        ;;
    trial)
        verified
        test "$(tool)" = 2
        bless
        report 'verified trial blessed'

        release config-2
        cps upgrade --yes
        test "$(config)" = 2
        cps verify --root /
        # The environment that CPS saved before the change is verified as well.
        test "$($bb grep -lF "digest=" /efi/loader/entries/cps-*.conf | $bb wc -l)" = 2
        report 'change to /etc applied live'

        release tool-3
        cps upgrade --live-only --yes
        # Updates that are available give a status of their own.
        refused cps upgrade --check
        test "$(tool)" = 2
        test "$($bb cat "$beneath/usr/share/cps-vm-tool")" = 2
        report 'change to /usr refused live and held back by --live-only'

        # Change the disk beneath the mount, where root can still write.
        refused $bb sh -c "echo forged > $beneath/usr/bin/ukify"
        $bb mv "$beneath/usr/bin/ukify" "$beneath/ukify"
        $bb cp "$beneath/ukify" "$beneath/usr/bin/ukify"
        $bb mv "$beneath/usr/bin/sbctl" "$beneath/sbctl"
        echo 3 > /proc/sys/vm/drop_caches
        refused $bb cat /usr/bin/ukify
        refused $bb cat /usr/bin/sbctl
        refused cps verify --root /
        $bb mv "$beneath/ukify" "$beneath/usr/bin/ukify"
        $bb mv "$beneath/sbctl" "$beneath/usr/bin/sbctl"
        echo 3 > /proc/sys/vm/drop_caches
        cps verify --root /
        report 'replaced and deleted files are caught'
        reboot blessed
        ;;
    blessed)
        verified
        test "$(tool) $(config)" = '2 2'
        report 'live change survived the reboot'
        # Without --stage: CPS has to stage this change by itself.
        cps upgrade --yes
        test "$(tool)" = 2
        cps boot finalize-trial
        for index in /volume/@environments/*/root/.cps/usr.erofs; do
            test "$($bb cat "${index%/.cps/*}/usr/share/cps-vm-tool")" = 3 || continue
            $bb cp "$index" /tmp/index
            printf forged | $bb dd of=/tmp/index bs=1 seek=4096 conv=notrunc
            $bb rm "$index"
            $bb cp /tmp/index "$index"
            seal "$index"
            report 'staged a trial and replaced its index'
        done
        reboot replaced
        ;;
    replaced)
        verified
        test "$(tool) $(config)" = '2 2'
        report 'fell back from the trial with a replaced index'
        cps boot discard-trial

        # The contents are right, but the kernel refuses a copy without a seal.
        # The next staged change seals it, which the final step checks.
        file=usr/share/cps-vm-kept
        $bb cp -p "$beneath/$file" "$beneath/copy"
        $bb mv "$beneath/copy" "$beneath/$file"
        echo 3 > /proc/sys/vm/drop_caches
        refused $bb cat /$file
        cps verify --root / > /tmp/verify 2>&1 && exit 1
        $bb grep "$file: lost its fs-verity seal" /tmp/verify
        cps verify --quick --root /
        report 'a lost seal is reported'

        cps upgrade --yes
        cps boot finalize-trial
        report 'staged from a verified environment'
        reboot final
        ;;
    final)
        verified
        test "$(tool) $(config)" = '3 2'
        test "$($bb cat /usr/share/cps-vm-kept)" = kept
        bless
        cps boot list
        report 'done'
        ;;
esac
