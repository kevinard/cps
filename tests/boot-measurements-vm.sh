#!/usr/bin/env bash
# Measured boot under OVMF Secure Boot and a software TPM. CPS signs a PCR 11
# policy into every UKI it builds, so TPM-bound LUKS2 unlock keeps working
# through a trial, blessing, and a failed trial's fallback, while a UKI that
# selects another root does not unseal. Runs one host per storage layout:
#   partuuid  Btrfs root by GPT PARTUUID, with a TPM-bound LUKS2 data volume
#   luks      Btrfs root inside TPM-bound LUKS2, found by filesystem UUID
set -euo pipefail
umask 022

case ${1:-both} in
    partuuid|luks) layouts=("$1") ;;
    both) layouts=(partuuid luks) ;;
    *) echo "Usage: $0 [partuuid|luks|both]" >&2; exit 2 ;;
esac

project=$(cd -- "$(dirname -- "$0")/.." && pwd)
source "$project/tests/systemd-boot-guest.sh"
cps=$(realpath -- "${CPS_BIN:-$project/target/debug/cps}")
qemu=${CPS_VM_QEMU:-qemu-system-x86_64}
kernel=${CPS_VM_KERNEL:-/boot/vmlinuz-linux}
release=${CPS_VM_KERNEL_RELEASE:-$(uname -r)}
modules_root=${CPS_VM_KERNEL_MODULES_ROOT:-/}
busybox=${CPS_VM_BUSYBOX:-/usr/lib/initcpio/busybox}
formatter=${CPS_VM_MKFS_BTRFS:-mkfs.btrfs}
systemd_boot=${CPS_VM_SYSTEMD_BOOT:-/usr/lib/systemd/boot/efi/systemd-bootx64.efi}
systemd=${CPS_VM_SYSTEMD_DIR:-/usr/lib/systemd}
code=${CPS_VM_OVMF_SECBOOT_CODE:-/usr/share/edk2/x64/OVMF_CODE.secboot.4m.fd}
vars=${CPS_VM_OVMF_VARS:-/usr/share/edk2/x64/OVMF_VARS.4m.fd}
accel=${CPS_VM_QEMU_ACCEL:-tcg}
for command in "$qemu" "$formatter" swtpm ukify sbctl cryptsetup python3 openssl cpio \
    mkfs.fat mcopy mmd sfdisk strip timeout modprobe; do
    command -v "$command" >/dev/null || { echo "Missing command: $command" >&2; exit 1; }
done
for file in "$cps" "$kernel" "$busybox" "$systemd_boot" "$code" "$vars" \
    "$systemd/systemd-pcrextend" "$systemd/systemd-cryptsetup" "$systemd/systemd-measure" \
    "$systemd/systemd-keyutil" "$systemd/boot/efi/linuxx64.efi.stub"; do
    test -r "$file" || { echo "Missing input: $file" >&2; exit 1; }
done

work=$(mktemp -d)
swtpm_pid= qemu_pid=
cleanup() {
    if [[ -n $qemu_pid ]]; then kill "$qemu_pid" 2>/dev/null || :; fi
    if [[ -n $swtpm_pid ]]; then kill "$swtpm_pid" 2>/dev/null || :; fi
    rm -rf -- "$work"
}
trap cleanup EXIT
cd -- "$work"

# Copy a host binary or library with its runtime dependencies.
ship() {
    local tree=$1 file
    shift
    for file in "$@"; do
        mkdir -p "$tree$(dirname -- "$file")"
        cp -L -- "$file" "$tree$file"
        copy_runtime_deps "$tree" "$file"
    done
}

# Decompress MODULES and their dependencies into TREE/modules, in load order.
stage_modules() {
    local tree=$1 module name
    shift
    mkdir -p "$tree/modules"
    : > "$tree/modules/load"
    for module in "$@"; do
        modprobe --config /dev/null --ignore-install --show-depends \
            --dirname "$modules_root" --set-version "$release" "$module"
    done | awk '$1 == "insmod" && !seen[$2]++ { print $2 }' | while read -r module; do
        name=${module##*/}
        name=${name%%.ko*}.ko
        case $module in
            *.zst) zstdcat "$module" > "$tree/modules/$name" ;;
            *.xz) xzcat "$module" > "$tree/modules/$name" ;;
            *.gz) zcat "$module" > "$tree/modules/$name" ;;
            *) cp "$module" "$tree/modules/$name" ;;
        esac
        printf '/modules/%s\n' "$name" >> "$tree/modules/load"
    done
}

# The initramfs every UKI embeds. It measures enter-initrd and leave-initrd
# into PCR 11 as systemd-pcrphase does, unlocks rd.luks.name= volumes with the
# TPM (falling back to the recovery key on /dev/vdb), and mounts the root and
# subvolume that the command line selects.
initrd=initrd-tree
mkdir -p "$initrd"/{bin,dev,proc,sys,run,newroot,etc}
cp -L -- "$busybox" "$initrd/bin/busybox"
copy_runtime_deps "$initrd" "$busybox"
ln -s busybox "$initrd/bin/sh"
: > "$initrd/etc/initrd-release" # systemd tools find /.extra only in an initrd
# Arch's initcpio BusyBox lacks these applets.
tools=()
for tool in mount umount insmod switch_root tr; do tools+=("$(command -v "$tool")"); done
ship "$initrd" "${tools[@]}" "$systemd/systemd-pcrextend" "$systemd/systemd-cryptsetup" \
    "$(command -v cryptsetup)" "$(command -v blkid)" \
    /usr/lib/cryptsetup/libcryptsetup-token-systemd-tpm2.so /usr/lib/libcryptsetup.so.12 \
    /usr/lib/libtss2-{esys,mu,rc,tcti-device}.so.0
stage_modules "$initrd" dm_crypt
cat > "$initrd/init" <<'INITRD'
#!/bin/sh
bb=/bin/busybox
mount -t devtmpfs devtmpfs /dev
exec </dev/console >/dev/console 2>&1
set -eu
export PATH=/usr/bin:/usr/sbin:/bin
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t efivarfs efivarfs /sys/firmware/efi/efivars
mount -t tmpfs tmpfs /run
while read -r module; do insmod "$module"; done < /modules/load
/usr/lib/systemd/systemd-pcrextend enter-initrd
root= flags= volumes= format=false
for arg in $($bb cat /proc/cmdline); do
    case $arg in
        root=*) root=${arg#root=} ;;
        rootflags=*) flags=${arg#rootflags=} ;;
        rd.luks.name=*) volumes="$volumes ${arg#rd.luks.name=}" ;;
        cps_vm_format) format=true ;;
    esac
done
(umask 077 && tr -d '\000' < /dev/vdb > /run/recovery)
for volume in $volumes; do
    uuid=${volume%%=*}
    name=${volume#*=}
    if $format; then
        device=vda2
        if [ "$name" = data ]; then device=vda3; fi
        cryptsetup luksFormat --batch-mode --type luks2 --uuid "$uuid" --pbkdf pbkdf2 \
            --pbkdf-force-iterations 1000 --key-file /run/recovery "/dev/$device"
        cryptsetup open --key-file /run/recovery "/dev/$device" "$name"
        if [ "$name" = root ]; then $bb dd if=/dev/vdc of=/dev/mapper/root bs=1M 2>/dev/null; fi
        echo "CPS_VM_INITRD: formatted $name"
        continue
    fi
    device=$(blkid -U "$uuid")
    if /usr/lib/systemd/systemd-cryptsetup attach "$name" "$device" - \
        tpm2-device=auto,headless=true; then
        echo "CPS_VM_INITRD: TPM unlocked $name"
    else
        echo "CPS_VM_INITRD: TPM refused $name"
        /usr/lib/systemd/systemd-cryptsetup attach "$name" "$device" /run/recovery headless=true
    fi
done
/usr/lib/systemd/systemd-pcrextend leave-initrd
case $root in
    PARTUUID=*) device=$(blkid -t "$root" -o device) ;;
    # The setup boot also attaches the unencrypted seed of the LUKS2 root.
    UUID=*) if $format; then device=/dev/mapper/root; else device=$(blkid -U "${root#UUID=}"); fi ;;
esac
mount -t btrfs -o "rw,$flags" "$device" /newroot
umount /run /sys/firmware/efi/efivars /sys /proc
exec switch_root /newroot /init-measured
INITRD
chmod 0755 "$initrd/init"
(cd "$initrd" && find . | cpio --quiet -o -H newc) | gzip -1 > initrd.img

# A signed test package whose versions make the trial and the failed trial.
mkdir -p proto/etc
openssl genpkey -algorithm ED25519 -outform DER -out private.der
"$cps" repo trust init --repo repo --publisher test --key private.der >/dev/null
cp repo/trust/1.json public.trust.json
for version in 1.0.0-0 2.0.0-0 3.0.0-0; do
    printf '%s\n' "$version" > proto/etc/cps-vm-version
    "$cps" manifest generate --proto proto --publisher test --version "$version" \
        test/measured-root > manifest.kdl
    "$cps" publish manifests --repo repo --proto proto --key private.der manifest.kdl
    cp repo/current "catalog-$version"
    if [[ $version == 1.0.0-0 ]]; then
        root=files/@
        "$cps" image create --root "$root" --repo "$work/repo" --trust-root public.trust.json
        "$cps" install --root "$root" -y test/measured-root
    fi
done
mkdir -p files/@var/lib/cps-vm files/@var/tmp files/@environments
chmod 1777 files/@var/tmp
mkdir -p "$root"/{bin,usr/bin,proc,sys,dev,run,tmp,var,volume,efi,boot}
cp -a repo "$root/repository"
cp catalog-* "$root/repository/"
cp catalog-2.0.0-0 "$root/repository/current"
cp -L -- "$busybox" "$root/bin/busybox"
copy_runtime_deps "$root" "$busybox"
ln -s busybox "$root/bin/sh"
ln -s ../../bin/busybox "$root/usr/bin/env"
strip --strip-debug -o "$root/usr/bin/cps" "$cps"
copy_runtime_deps "$root" "$cps"
# ukify, systemd-measure, systemd-keyutil, sbctl, and the TPM enrollment tools
# build and sign UKIs in the guest as on a real host.
python=$(python3 -c 'import sys; print(f"python{sys.version_info[0]}.{sys.version_info[1]}")')
ship "$root" "${tools[@]}" "$(command -v python3)" "$(command -v ukify)" "$(command -v sbctl)" \
    "$(command -v openssl)" "$(command -v blkid)" "$(command -v systemd-cryptenroll)" \
    "$systemd/systemd-pcrextend" "$systemd/systemd-measure" "$systemd/systemd-keyutil" \
    /usr/lib/libcryptsetup.so.12 /usr/lib/libtss2-{esys,mu,rc,tcti-device}.so.0
mkdir -p "$root/usr/lib/systemd/boot/efi"
cp "$systemd/boot/efi/linuxx64.efi.stub" "$root/usr/lib/systemd/boot/efi/"
mkdir -p "$root/usr/lib/$python/site-packages"
(cd "/usr/lib/$python" && find . -path ./site-packages -prune -o -name __pycache__ -prune -o -print | \
    cpio --quiet -pdm "$work/$root/usr/lib/$python")
cp -r "/usr/lib/$python/site-packages/"{pefile.py,peutils.py,ordlookup} "$root/usr/lib/$python/site-packages/"
for library in "$root/usr/lib/$python/lib-dynload/"*.so; do
    copy_runtime_deps "$root" "/usr/lib/$python/lib-dynload/${library##*/}" 2>/dev/null || :
done
for library in "$root"/usr/lib/systemd/lib*.so; do
    [[ -e $library ]] && ln -sfn "systemd/${library##*/}" "$root/usr/lib/${library##*/}"
done
printf 'root:x:0:0:root:/root:/bin/sh\n' > "$root/etc/passwd"
printf 'root:x:0:\n' > "$root/etc/group"
prepare_fat_modules "$root" "$release" "$modules_root"
cp "$kernel" "$root/boot/vmlinuz"
cp initrd.img "$root/boot/initrd"
install -m755 "$project/tests/boot-measurements-guest.sh" "$root/init-measured"

for layout in "${layouts[@]}"; do
    rm -rf -- disk.raw seed.btrfs vars.fd tpm esp esp.fat setup.efi boot.part ./*.log*
    root_uuid=7adff456-af50-498f-b39a-dcf87cb4a7c1
    luks_uuid=3a1e5f0c-7d9b-4e2a-8c4f-1b6d2e9a0c57
    printf '%s\n' "$layout" > files/@var/lib/cps-vm/layout
    printf 'setup\n' > files/@var/lib/cps-vm/step
    truncate -s 2048M disk.raw
    if [[ $layout == partuuid ]]; then
        sfdisk --quiet disk.raw <<PARTITIONS
label: gpt
start=2048,size=524288,type=uefi
size=3145728,type=linux,uuid=$root_uuid
size=131072,type=linux
PARTITIONS
        options="rd.luks.name=$luks_uuid=data rw console=ttyS0 loglevel=3"
        cat > files/@/etc/cps-vm.env <<ENV
options='$options'
root_args='--root-partuuid $root_uuid'
root_property='root-partuuid="$root_uuid"'
luks_device=/dev/vda3
ENV
        seed_args=()
    else
        sfdisk --quiet disk.raw <<PARTITIONS
label: gpt
start=2048,size=524288,type=uefi
size=3407872,type=linux
PARTITIONS
        options="rd.luks.name=$luks_uuid=root rw console=ttyS0 loglevel=3"
        cat > files/@/etc/cps-vm.env <<ENV
options='$options'
root_args=
root_property=
luks_device=/dev/vda2
ENV
        seed_args=(-drive "if=virtio,format=raw,readonly=on,file=seed.btrfs")
    fi
    truncate -s 1536M seed.btrfs
    "$formatter" -q -f --rootdir files --subvol default:@ --subvol rw:@var \
        --subvol rw:@environments seed.btrfs
    fsid=$(blkid -o value -s UUID seed.btrfs)
    if [[ $layout == partuuid ]]; then
        dd if=seed.btrfs of=disk.raw bs=1M seek=257 conv=notrunc,sparse status=none
    fi
    mkdir -p esp/EFI/BOOT
    cp "$systemd_boot" esp/EFI/BOOT/BOOTX64.EFI
    truncate -s 256M esp.fat
    mkfs.fat -F 32 esp.fat >/dev/null
    mcopy -s -i esp.fat esp/EFI ::/
    printf 'cps-vm-recovery' > recovery.key
    truncate -s 1M recovery.key
    cp "$vars" vars.fd
    mkdir tpm

    # Boot until the guest powers off. Every reboot is a cold start with a
    # fresh swtpm on the same state, as a power cycle would be. OVMF with SMM
    # under KVM sometimes hangs on a warm reset, when starting a second vCPU,
    # or before it reaches the boot loader; a start that stalls before the
    # boot loader changes nothing and is retried.
    vm() {
        local log=$1 attempt
        shift
        : > "$log"
        while :; do
            for attempt in 1 2 3; do
                rm -f tpm/sock boot.part
                swtpm socket --tpm2 --tpmstate "dir=$work/tpm" --terminate \
                    --ctrl "type=unixio,path=$work/tpm/sock" &
                swtpm_pid=$!
                for _ in {1..100}; do [[ -S tpm/sock ]] && break; sleep 0.1; done
                timeout "${CPS_VM_TIMEOUT:-1800}" "$qemu" \
                    -machine "q35,smm=on,accel=$accel" -m 2048 -smp 1 -nic none -display none \
                    -monitor none -vga none -serial file:boot.part -no-reboot \
                    -global driver=cfi.pflash01,property=secure,value=on \
                    -drive "if=pflash,format=raw,unit=0,readonly=on,file=$code" \
                    -drive if=pflash,format=raw,unit=1,file=vars.fd \
                    -chardev "socket,id=tpm,path=$work/tpm/sock" -tpmdev emulator,id=tpm0,chardev=tpm \
                    -device tpm-tis,tpmdev=tpm0 \
                    -drive if=virtio,format=raw,file=disk.raw \
                    -drive if=virtio,format=raw,readonly=on,file=recovery.key "$@" &
                qemu_pid=$!
                for _ in {1..180}; do
                    if grep -qs 'BdsDxe: starting' boot.part || ! kill -0 "$qemu_pid" 2>/dev/null; then
                        break 2
                    fi
                    sleep 1
                done
                echo "OVMF stalled before the boot loader (attempt $attempt)" >&2
                kill "$qemu_pid"
                wait "$qemu_pid" || :
                wait "$swtpm_pid" || :
            done
            wait "$qemu_pid" ||
                { cat boot.part >> "$log"; tr -d '\r' < "$log" | tail -120 >&2; return 1; }
            wait "$swtpm_pid" || :
            swtpm_pid= qemu_pid=
            cat boot.part >> "$log"
            grep -q 'reboot: Restarting system' boot.part || break
        done
        tr -d '\r' < "$log" > "$log.clean"
    }
    # Setup mode boots an unsigned UKI that formats LUKS2, enrolls Secure
    # Boot keys, and registers the first environment with a signed PCR 11
    # policy.
    if [[ $layout == partuuid ]]; then
        root_param="root=PARTUUID=$root_uuid"
    else
        root_param="root=UUID=$fsid"
    fi
    ukify build --config=/dev/null --linux="$kernel" --initrd=initrd.img \
        --cmdline="$root_param rootflags=subvol=@ $options cps_vm_format" \
        --os-release=$'ID=canopa\nNAME=Canopa setup\n' --output=setup.efi >/dev/null 2>&1
    mmd -i esp.fat ::/EFI/Linux
    mcopy -i esp.fat setup.efi ::/EFI/Linux/setup.efi
    dd if=esp.fat of=disk.raw bs=1M seek=1 conv=notrunc,sparse status=none
    vm setup.log "${seed_args[@]}"
    grep -Fx 'CPS_VM_MEASURE: registered the first environment' setup.log.clean
    # Secure Boot from here on: trial, blessing, failed trial, fallback, and
    # an unauthorized root selection.
    vm boot.log
    cat boot.log.clean
    log=boot.log.clean
    grep -Fx 'CPS_VM_MEASURE: Secure Boot enforcing' "$log"
    grep -Fx 'CPS_VM_MEASURE: enrolled the TPM with the PCR public key, PCR 7 and PCR 12' "$log"
    grep -Fx 'CPS_VM_MEASURE: trial blessed' "$log"
    grep -Fx 'CPS_VM_MEASURE: blessed trial is the default' "$log"
    test "$(grep -Fxc 'CPS_VM_MEASURE: failed trial left unblessed' "$log")" = 2
    grep -Fx 'CPS_VM_MEASURE: fallback after the failed trial' "$log"
    grep -Fx 'CPS_VM_MEASURE: unauthorized root selection matches no record' "$log"
    # The first boot predates enrollment, and the forged UKI must not unseal.
    volume=data
    if [[ $layout == luks ]]; then volume=root; fi
    test "$(grep -Fxc "CPS_VM_INITRD: TPM refused $volume" "$log")" = 2
    test "$(grep -Fxc "CPS_VM_INITRD: TPM unlocked $volume" "$log")" = 5
    test "$(grep -Fc 'CPS_VM_MEASURE: PCR 11 matches cps-' "$log")" = 6
    # The last refusal is the forged UKI's.
    test "$(grep -E '^CPS_VM_(INITRD: TPM|MEASURE: unauthorized)' "$log" | tail -n 2)" = \
        "CPS_VM_INITRD: TPM refused $volume
CPS_VM_MEASURE: unauthorized root selection matches no record"
    echo "Verified measured boot on the $layout layout"
done
