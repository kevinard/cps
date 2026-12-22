#!/bin/sh
# PID 1 of every root that tests/boot-measurements-vm.sh boots. A step file
# on the shared /var drives the scenario across reboots: setup, enroll,
# trial, blessed, failed trial, fallback, and a forged UKI. It stands in for
# systemd: it runs systemd-pcrextend for the sysinit and ready phases, the
# health check, and blesses a trial as systemd-bless-boot would.
bb=/bin/busybox
mount -t devtmpfs devtmpfs /dev
exec </dev/console >/dev/console 2>&1
set -eu
trap '$bb sync; $bb poweroff -f' EXIT
export PATH=/usr/bin:/bin
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t efivarfs efivarfs /sys/firmware/efi/efivars
mount -t securityfs securityfs /sys/kernel/security
mount -t tmpfs tmpfs /run
mount -t tmpfs tmpfs /tmp
while read -r module name; do insmod "$module"; done < "/vm-modules/$($bb uname -r)/load"
device=$($bb awk '$2 == "/" { print $1 }' /proc/mounts)
mount -t vfat /dev/vda1 /efi
mount -t btrfs -o subvolid=5 "$device" /volume
mount -t btrfs -o subvol=@var "$device" /var
. /etc/cps-vm.env
(umask 077 && tr -d '\000' < /dev/vdb > /run/recovery)
step=$($bb cat /var/lib/cps-vm/step)
key=/var/lib/sbctl/keys/pcr
next() {
    echo "$1" > /var/lib/cps-vm/step
    $bb sync
}
reboot() {
    $bb sync
    trap - EXIT
    umount /var /volume /efi
    exec $bb reboot -f
}

if [ "$step" = setup ]; then
    sbctl create-keys
    sbctl enroll-keys --yes-this-might-brick-my-machine
    sbctl sign /efi/EFI/BOOT/BOOTX64.EFI
    $bb mkdir -p "$key"
    $bb chmod 0700 "$key"
    openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 -out "$key/private.pem"
    openssl pkey -in "$key/private.pem" -pubout -out "$key/public.pem"
    cps image adopt --root /
    cps publisher set-repository --root / --repo test=/repository
    $bb chown 0:0 /volume/@environments
    $bb chmod 0755 /volume/@environments
    $bb mkdir -p /etc/cps
    $bb cp /repository/trust/1.json /etc/cps/test.trust.json
    $bb cat > /etc/cps/image.kdl <<CONFIG
schema-version 1 kind="image-config"
publisher "test" {
    repository "/repository"
    trust-root "test.trust.json"
}
boot-btrfs volume="/volume" environments="/volume/@environments" esp="/efi" $root_property initrd="boot/initrd" uki=#true options="$options" pcr-private-key="$key/private.pem" pcr-public-key="$key/public.pem"
CONFIG
    # shellcheck disable=SC2086 # root_args is empty or a flag and its value
    cps boot activate --known-good --uki --root /volume/@ --btrfs-volume /volume --esp /efi \
        --initrd boot/initrd $root_args --options "$options" \
        --pcr-private-key "$key/private.pem" --pcr-public-key "$key/public.pem"
    $bb rm -r /efi/EFI/Linux
    next enroll
    echo 'CPS_VM_MEASURE: registered the first environment'
    exit 0
fi

# systemd-pcrphase-sysinit.service and systemd-pcrphase.service.
/usr/lib/systemd/systemd-pcrextend sysinit
/usr/lib/systemd/systemd-pcrextend ready
flags=
for arg in $($bb cat /proc/cmdline); do
    case $arg in rootflags=*) flags=$arg ;; esac
done
id= counted=false
for entry in /efi/loader/entries/cps-*.conf; do
    if $bb grep -qF " $flags " "$entry"; then
        name=${entry##*/}
        id=${name%%+*}
        id=${id%.conf}
        case $name in *+*) counted=true ;; esac
    fi
done
pcr=$(tr A-F a-f < /sys/class/tpm/tpm0/pcr-sha256/11)
cps boot measurements --esp /efi
expected=$(cps boot measurements --esp /efi |
    $bb awk -v id="$id" '$1 == id && $3 == "enter-initrd:leave-initrd:sysinit:ready" { print $4 }')
if [ -n "$id" ] && [ "$pcr" = "$expected" ]; then
    echo "CPS_VM_MEASURE: PCR 11 matches $id"
elif [ "$step" = forged ]; then
    echo 'CPS_VM_MEASURE: unauthorized root selection matches no record'
    next done
    exit 0
else
    echo "CPS_VM_MEASURE: PCR 11 $pcr matches no record"
    exit 1
fi
version=$($bb cat /etc/cps-vm-version)

case $step in
    enroll)
        # efivarfs files start with four bytes of attributes.
        secure_boot=$($bb hexdump -v -e '1/1 "%u\n"' \
            /sys/firmware/efi/efivars/SecureBoot-8be4df61-93ca-11d2-aa0d-00e098032b8c | $bb sed -n 5p)
        test "$secure_boot" = 1
        echo 'CPS_VM_MEASURE: Secure Boot enforcing'
        systemd-cryptenroll --unlock-key-file=/run/recovery --tpm2-device=auto \
            --tpm2-public-key="$key/public.pem" --tpm2-public-key-pcrs=11 \
            --tpm2-pcrs=7+12:sha256=0000000000000000000000000000000000000000000000000000000000000000 \
            "$luks_device"
        echo 'CPS_VM_MEASURE: enrolled the TPM with the PCR public key, PCR 7 and PCR 12'
        cps upgrade --stage --yes
        # cps-finalize-trial.service merges /etc into the trial at shutdown.
        cps boot finalize-trial
        next trial
        reboot
        ;;
    trial)
        test "$counted" = true
        test "$version" = 2.0.0-0
        cps verify --quick --root /
        # What systemd-bless-boot.service does at boot-complete.target.
        for entry in /efi/loader/entries/"$id"+*.conf; do
            $bb mv "$entry" "/efi/loader/entries/$id.conf"
        done
        echo 'CPS_VM_MEASURE: trial blessed'
        next blessed
        reboot
        ;;
    blessed)
        test "$counted" = false
        test "$version" = 2.0.0-0
        echo 'CPS_VM_MEASURE: blessed trial is the default'
        $bb cp /repository/catalog-3.0.0-0 /repository/current
        cps upgrade --stage --yes
        cps boot finalize-trial
        next failing
        reboot
        ;;
    failing)
        if [ "$version" = 3.0.0-0 ]; then
            # Stand in for a failed health check: never bless this trial.
            test "$counted" = true
            echo 'CPS_VM_MEASURE: failed trial left unblessed'
            reboot
        fi
        test "$counted" = false
        test "$version" = 2.0.0-0
        echo 'CPS_VM_MEASURE: fallback after the failed trial'
        # Sign a UKI for the failed trial's root with the db key, as someone
        # holding it could, but without the host PCR key.
        failed=$(echo /efi/loader/entries/cps-*+0-2.conf)
        test -f "$failed"
        subvolid=$($bb sed -n 's/^# cps-btrfs-subvolid //p' "$failed")
        cmdline=$($bb sed -n 's/^# cps-uki-cmdline //p' "/efi/loader/entries/$id.conf" |
            $bb sed "s/rootflags=subvolid=[0-9]*/rootflags=subvolid=$subvolid/")
        openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 -out /run/forged.pem
        openssl pkey -in /run/forged.pem -pubout -out /run/forged.pub
        (cd /run && ukify build --linux=/boot/vmlinuz --initrd=/boot/initrd --no-sign-kernel \
            --os-release='ID=forged' --cmdline="$cmdline" --pcr-private-key=/run/forged.pem \
            --pcr-public-key=/run/forged.pub --output=/run/forged.efi)
        sbctl sign /run/forged.efi
        $bb mkdir -p /efi/EFI/forged
        $bb cp /run/forged.efi /efi/EFI/forged/uki.efi
        printf 'title Forged\nuki /EFI/forged/uki.efi\n' > /efi/loader/entries/forged.conf
        # LoaderEntryOneShot: attributes, then the UTF-16 entry ID, in the
        # single write efivarfs requires.
        {
            printf '\007\000\000\000'
            for char in f o r g e d . c o n f; do printf '%s\000' "$char"; done
            printf '\000\000'
        } > /run/oneshot
        $bb dd if=/run/oneshot bs=64 \
            of=/sys/firmware/efi/efivars/LoaderEntryOneShot-4a67b082-0a4c-41cf-b6c7-440b29bb8c4f
        next forged
        trap - EXIT
        umount /var /volume /efi
        exec $bb reboot -f
        ;;
esac
exit 1
