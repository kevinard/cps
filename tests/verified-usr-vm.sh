#!/usr/bin/env bash
# A verified /usr under OVMF Secure Boot, with CPS, systemd's initramfs and
# mount.composefs as on a real host. Stages and blesses a verified trial,
# applies a live change beside it, catches files changed on the disk, and falls
# back from a trial whose index was replaced.
set -euo pipefail
umask 022

project=$(cd -- "$(dirname -- "$0")/.." && pwd)
source "$project/tests/systemd-boot-guest.sh"
cps=$(realpath -- "${CPS_BIN:-$project/target/debug/cps}")
qemu=${CPS_VM_QEMU:-qemu-system-x86_64}
kernel=${CPS_VM_KERNEL:-/boot/vmlinuz-linux}
release=${CPS_VM_KERNEL_RELEASE:-$(uname -r)}
modules_root=${CPS_VM_KERNEL_MODULES_ROOT:-/}
busybox=${CPS_VM_BUSYBOX:-/usr/lib/initcpio/busybox}
formatter=${CPS_VM_MKFS_BTRFS:-mkfs.btrfs}
prebuilt=${CPS_VM_INITRD:-}
composefs=${CPS_VM_MOUNT_COMPOSEFS:-$(command -v mount.composefs || :)}
systemd_boot=${CPS_VM_SYSTEMD_BOOT:-/usr/lib/systemd/boot/efi/systemd-bootx64.efi}
stub=${CPS_VM_SYSTEMD_STUB:-/usr/lib/systemd/boot/efi/linuxx64.efi.stub}
code=${CPS_VM_OVMF_SECBOOT_CODE:-/usr/share/edk2/x64/OVMF_CODE.secboot.4m.fd}
vars=${CPS_VM_OVMF_VARS:-/usr/share/edk2/x64/OVMF_VARS.4m.fd}
accel=${CPS_VM_QEMU_ACCEL:-tcg}
for command in "$qemu" "$formatter" ukify sbctl python3 openssl cpio mkfs.erofs \
    mkfs.fat mcopy mmd sfdisk strip timeout modprobe; do
    command -v "$command" >/dev/null || { echo "Missing command: $command" >&2; exit 1; }
done
for file in "$cps" "$kernel" "$busybox" "${prebuilt:-$composefs}" "$systemd_boot" "$stub" "$code" \
    "$vars"; do
    test -r "$file" || { echo "Missing input: ${file:-mount.composefs}" >&2; exit 1; }
done

work=$(mktemp -d)
qemu_pid=
cleanup() {
    if [[ -n $qemu_pid ]]; then kill "$qemu_pid" 2>/dev/null || :; fi
    rm -rf -- "$work"
}
trap cleanup EXIT
cd -- "$work"

# The initramfs is systemd's, with mount.composefs and no CPS code: the one in
# CPS_VM_INITRD, or one built here.
if [[ -n $prebuilt ]]; then
    cp -- "$prebuilt" initrd.img
    chmod u+w initrd.img
else
    # CPS_VM_MOUNT_COMPOSEFS can use a library that is not installed.
    library=$(ldd "$composefs" | awk '$1 == "libcomposefs.so.1" { print $3 }')
    mkdir -p hooks/install
    cat > hooks/install/verified-usr <<HOOK
build() {
    add_binary "$composefs" /usr/bin/mount.composefs
    add_file "$(realpath -- "$library")" /usr/lib/libcomposefs.so.1
    add_module erofs
    add_module overlay
}
HOOK
    cat > mkinitcpio.conf <<'CONF'
MODULES=(virtio_pci virtio_blk btrfs)
HOOKS=(base systemd verified-usr)
COMPRESSION=zstd
CONF
    mkinitcpio -c mkinitcpio.conf -k "$release" -r "$modules_root" -D hooks \
        -D /usr/lib/initcpio -g initrd.img > mkinitcpio.log 2>&1 ||
        { cat mkinitcpio.log >&2; exit 1; }
fi
# An emergency reboots, so that a boot that fails there uses up an attempt. The
# kernel unpacks this archive over the initramfs.
dropin=emergency/etc/systemd/system/emergency.service.d
mkdir -p "$dropin"
cat > "$dropin/reboot.conf" <<'UNIT'
[Service]
ExecStartPre=
ExecStart=
ExecStart=/bin/sh -c 'journalctl --no-pager -o cat -u sysusr-usr.mount > /dev/console; echo "CPS_VM_INITRD: emergency" > /dev/console; systemctl reboot --force --force'
UNIT
truncate -s %4 initrd.img
(cd emergency && find . -mindepth 1 | cpio --quiet -o -H newc) >> initrd.img

# The guest's /usr is a package, because an index covers only files that a
# package or trigger accounts for.
base=proto-base
mkdir -p "$base"/usr/{bin,lib/systemd/boot/efi}
ship() {
    local file
    for file in "$@"; do
        mkdir -p "$base$(dirname -- "$file")"
        cp -L -- "$file" "$base$file"
        copy_runtime_deps "$base" "$file" merged
    done
}
tools=()
for tool in mount umount insmod tr python3 ukify sbctl openssl blkid mkfs.erofs; do
    tools+=("$(realpath -s -- "$(command -v "$tool")")")
done
ship "${tools[@]}"
cp -L -- "$busybox" "$base/usr/bin/busybox"
copy_runtime_deps "$base" "$busybox" merged
ln -s busybox "$base/usr/bin/sh"
ln -s busybox "$base/usr/bin/env"
strip --strip-debug -o "$base/usr/bin/cps" "$cps"
copy_runtime_deps "$base" "$cps" merged
cp "$stub" "$base/usr/lib/systemd/boot/efi/linuxx64.efi.stub"
printf 'ID=canopa\nNAME=Canopa\n' > "$base/usr/lib/os-release"
python=$(python3 -c 'import sys; print(f"python{sys.version_info[0]}.{sys.version_info[1]}")')
mkdir -p "$base/usr/lib/$python/site-packages"
(cd "/usr/lib/$python" && find . \( -path ./site-packages -o -path ./test -o -path ./idlelib \
    -o -path ./ensurepip -o -name 'config-*' -o -name __pycache__ \) -prune -o -print |
    cpio --quiet -pdm "$work/$base/usr/lib/$python")
cp -r "/usr/lib/$python/site-packages/"{pefile.py,peutils.py,ordlookup} \
    "$base/usr/lib/$python/site-packages/"
find "$base" -name __pycache__ -prune -exec rm -r {} +
# Leave out modules with a library that this host lacks, such as Tk.
for library in "$base/usr/lib/$python/lib-dynload/"*.so; do
    copy_runtime_deps "$base" "/usr/lib/$python/lib-dynload/${library##*/}" merged 2>/dev/null ||
        rm "$library"
done

# One catalog per step: a change to /usr, one to /etc, and another to /usr.
openssl genpkey -algorithm ED25519 -outform DER -out private.der
"$cps" repo trust init --repo repo --publisher test --key private.der >/dev/null
cp repo/trust/1.json public.trust.json
publish() {
    "$cps" manifest generate --proto "$1" --publisher test --version "$2" "$3" > manifest.kdl
    "$cps" publish manifests --repo repo --proto "$1" --key private.der manifest.kdl >/dev/null
}
mkdir -p proto-tool/usr/share proto-config/etc
echo kept > proto-tool/usr/share/cps-vm-kept # the same in every version
release_tool() { echo "$1" > proto-tool/usr/share/cps-vm-tool; publish proto-tool "$1.0.0-0" test/tool; }
release_config() { echo "$1" > proto-config/etc/cps-vm-config; publish proto-config "$1.0.0-0" test/config; }
publish "$base" 1.0.0-0 test/base
release_tool 1
release_config 1
root=files/@
mkdir -p files/@var/lib/cps-vm files/@var/tmp files/@environments
chmod 1777 files/@var/tmp
"$cps" image create --root "$root" --repo "$work/repo" --trust-root public.trust.json
"$cps" install --root "$root" -y test/base test/tool test/config
release_tool 2
cp repo/current catalog-tool-2
release_config 2
cp repo/current catalog-config-2
release_tool 3
cp repo/current catalog-tool-3
cp -a repo files/@var/lib/cps-vm/repository
cp catalog-* files/@var/lib/cps-vm/
echo setup > files/@var/lib/cps-vm/step

mkdir -p "$root"/{etc,proc,sys,dev,run,tmp,var,volume,efi,boot}
for link in bin:usr/bin sbin:usr/bin lib:usr/lib lib64:usr/lib; do
    ln -s "${link#*:}" "$root/${link%%:*}"
done
printf 'root:x:0:0:root:/root:/bin/sh\n' > "$root/etc/passwd"
printf 'root:x:0:\n' > "$root/etc/group"
prepare_fat_modules "$root" "$release" "$modules_root"
cp "$kernel" "$root/boot/vmlinuz"
cp initrd.img "$root/boot/initrd"
install -m755 "$project/tests/verified-usr-guest.sh" "$root/init-verified"

root_uuid=7adff456-af50-498f-b39a-dcf87cb4a7c1
options="init=/init-verified rw console=ttyS0 loglevel=3 systemd.show_status=false"
cat > "$root/etc/cps-vm.env" <<ENV
options='$options'
root_uuid=$root_uuid
ENV
truncate -s 2304M disk.raw
sfdisk --quiet disk.raw <<PARTITIONS
label: gpt
start=2048,size=1048576,type=uefi
size=3407872,type=linux,uuid=$root_uuid
PARTITIONS
truncate -s 1664M seed.btrfs
"$formatter" -q -f --rootdir files --subvol default:@ --subvol rw:@var \
    --subvol rw:@environments seed.btrfs
dd if=seed.btrfs of=disk.raw bs=1M seek=513 conv=notrunc,sparse status=none
# Setup mode boots an unsigned UKI, which enrolls the keys and registers the
# first environment.
mkdir -p esp/EFI/{BOOT,Linux}
cp "$systemd_boot" esp/EFI/BOOT/BOOTX64.EFI
ukify build --config=/dev/null --linux="$kernel" --initrd=initrd.img \
    --cmdline="root=PARTUUID=$root_uuid rootflags=subvol=@ $options" \
    --os-release=$'ID=canopa\nNAME=Canopa setup\n' --output=esp/EFI/Linux/setup.efi >/dev/null 2>&1
truncate -s 512M esp.fat
mkfs.fat -F 32 esp.fat >/dev/null
mcopy -s -i esp.fat esp/EFI ::/
dd if=esp.fat of=disk.raw bs=1M seek=1 conv=notrunc,sparse status=none
cp "$vars" vars.fd

# Boot until the guest powers off. Every reboot is a cold start, and a start
# that stalls in OVMF is retried, as in boot-measurements-vm.sh.
boot() {
    local attempt
    for attempt in 1 2 3; do
        rm -f boot.part
        timeout "${CPS_VM_TIMEOUT:-1800}" "$qemu" \
            -machine "q35,smm=on,accel=$accel" -cpu max -m 2048 -smp 1 -nic none -display none \
            -monitor none -vga none -serial file:boot.part -no-reboot \
            -global driver=cfi.pflash01,property=secure,value=on \
            -drive "if=pflash,format=raw,unit=0,readonly=on,file=$code" \
            -drive if=pflash,format=raw,unit=1,file=vars.fd \
            -drive if=virtio,format=raw,file=disk.raw &
        qemu_pid=$!
        for _ in {1..180}; do
            if grep -qs 'BdsDxe: starting' boot.part || ! kill -0 "$qemu_pid" 2>/dev/null; then
                wait "$qemu_pid"
                return
            fi
            sleep 1
        done
        echo "OVMF stalled before the boot loader (attempt $attempt)" >&2
        kill "$qemu_pid"
        wait "$qemu_pid" || :
    done
    return 1
}
: > boot.log
for _ in {1..12}; do
    boot || { tr -d '\r' < boot.part | tail -120 >&2; exit 1; }
    tr -d '\r' < boot.part | tee -a boot.log
    grep -q 'reboot: Restarting system' boot.part || break
done
while read -r line; do
    grep -Fxq "CPS_VM_USR: $line" boot.log || { echo "Missing: $line" >&2; exit 1; }
done <<'LINES'
registered the first environment
staged a verified trial under Secure Boot
verified trial blessed
change to /etc applied live
change to /usr refused live and held back by --live-only
replaced and deleted files are caught
live change survived the reboot
staged a trial and replaced its index
fell back from the trial with a replaced index
staged from a verified environment
done
LINES
test "$(grep -Fc 'CPS_VM_INITRD: emergency' boot.log)" = 2
test "$(grep -Fc 'has wrong fs-verity' boot.log)" = 2
echo "Verified a verified /usr"
