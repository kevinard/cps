#!/usr/bin/env bash
# Exercise --trigger-sandbox=landlock in a caller that cannot create
# namespaces or mounts: declared outputs, confinement, leftover processes,
# timeouts, and recovery after CPS dies while a handler runs.
set -euo pipefail
project=$(cd -- "$(dirname -- "$0")/.." && pwd)
cps=${CPS_BIN:-$project/target/debug/cps}

# The runner needs CAP_SYS_CHROOT, which a user namespace gives without root.
# Its own PID namespace also holds every process the test starts.
if [[ -z ${CPS_TEST_NAMESPACE:-} ]]; then
    namespace=(unshare --user --map-root-user --mount --pid --fork --mount-proc)
    if ! "${namespace[@]}" true; then
        echo 'Skipping: this test needs unprivileged user namespaces' >&2
        [[ -z ${CPS_TEST_REQUIRE_SANDBOX:-} ]] || exit 1
        exit 0
    fi
    CPS_TEST_NAMESPACE=1 exec "${namespace[@]}" "$0" "$@"
fi

# shellcheck source=tests/support/runtime.sh
source "$project/tests/support/runtime.sh"
for command in ldd openssl rg; do
    command -v "$command" >/dev/null || { echo "Missing command: $command" >&2; exit 1; }
done
work=$(mktemp -d)
cleanup() {
    # Never remove anything through the mounts below.
    umount -l "$work/mounted/proc" "$work/mounted/dev/null" 2> /dev/null || true
    [[ -n ${KEEP:-} ]] || rm -rf --one-file-system -- "$work"
}
trap cleanup EXIT
cd "$work"

# Any Landlock domain refuses mounts, and with them Bubblewrap.
confined=()
if setpriv --help | rg -q landlock-access; then
    writes=write-file,remove-dir,remove-file,make-dir,make-reg,make-sym,make-fifo,make-sock,make-char,make-block,refer,truncate
    confined=(setpriv --no-new-privs --landlock-access "fs:$writes"
        --landlock-rule "path-beneath:$writes:$work" --landlock-rule "path-beneath:write-file:/dev/null")
fi
landlock() {
    local command=$1
    shift
    "${confined[@]}" "$cps" "$command" --trigger-sandbox=landlock "$@"
}

openssl genpkey -algorithm ED25519 -outform DER -out private.der
"$cps" repo trust init --repo repo --publisher canopa --key private.der >/dev/null
publish() {
    printf 'schema-version 1 kind="package-manifest"\npackage "%s" publisher="canopa" version="%s" {\n%s}\n' \
        "$1" "${3:-1.0.0-0}" "$2" > manifest.kdl
    "$cps" publish manifests --repo repo --proto proto --key private.der manifest.kdl > /dev/null
}
# Publish a package whose trigger runs the handler on standard input, which
# reads /etc/mode to decide what to do.
mkdir -p proto/usr/libexec proto/usr/share/test-items
publish test/runtime "$(ship_runtime proto /usr/bin/bash /usr/bin/cat /usr/bin/chmod /usr/bin/chroot /usr/bin/ln /usr/bin/mkdir /usr/bin/mv /usr/bin/rm /usr/bin/sleep /usr/bin/sort)
    symlink \"bin\" target=\"usr/bin\"
"
cat > proto/usr/libexec/test-index <<'HANDLER'
#!/usr/bin/bash
set -u
cd /usr/share/test-items
mode=
[[ ! -e /etc/mode ]] || mode=$(</etc/mode)
denied() { ! "$@" 2> "$TMPDIR/denied" || exit 10; }
write() { echo x > "$1"; }
denied write /usr/bin/escape
denied write /escape
denied write /etc/mode
denied write /usr/lib/sysimage/cps/escape
denied ln /usr/libexec/test-index linked
denied chroot / /usr/bin/bash -c :
# The supervisor and CPS.
denied kill -0 "$PPID"
denied eval 'exec 3<>/dev/tcp/127.0.0.1/22'
[[ -z ${CPS_TEST_SECRET-} && $CPS_TRIGGER == test/index:index ]] || exit 11
case $mode in
fail) exit 42 ;;
hang) sleep 60 < "$0" & sleep 60 ;;
undeclared) echo x > undeclared ;;
chmod) chmod 0700 a.item ;;
outside) chmod 0600 /usr/libexec/test-index ;;
remove) rm a.item ;;
esac
rm -rf cache
mkdir -p cache/nested
cat ./*.item | sort > cache/index.new
mv cache/index.new cache/index
ln -s ../index cache/nested/link
echo run >> runs
# This must not outlive the handler: it could write after CPS looks. The
# image has no /dev/null, which Bash would otherwise open here.
sleep 60 < "$0" &
HANDLER
chmod 0755 proto/usr/libexec/test-index
echo alpha > proto/usr/share/test-items/a.item
echo bravo > proto/usr/share/test-items/b.item
publish test/index '    require "test/runtime"
    dir "usr/share/test-items" mode="0755"
    file "usr/libexec/test-index" mode="0755"
    trigger "index" timeout=2 {
        run "usr/libexec/test-index"
        watch "usr/share/test-items/*.item"
        output "usr/share/test-items/cache"
        output "usr/share/test-items/runs"
    }
'
publish test/a '    file "usr/share/test-items/a.item" mode="0644"
'
publish test/b '    file "usr/share/test-items/b.item" mode="0644"
'
# systemd-hwdb needs /proc, which the caller mounts in the image.
tool=$(command -v systemd-hwdb)
mkdir -p proto/usr/lib/udev/hwdb.d
printf 'test:cps:*\n CPS_TEST=found\n' > proto/usr/lib/udev/hwdb.d/test.hwdb
cat > proto/usr/libexec/test-hwdb <<HANDLER
#!/usr/bin/bash
set -eu
if cat /proc/1/root/etc/passwd > /dev/null 2>&1; then exit 9; fi
exec $tool --strict update
HANDLER
chmod 0755 proto/usr/libexec/test-hwdb
publish test/filesystem '    dir "dev" mode="0755"
    dir "proc" mode="0555"
'
publish test/hwdb "$(ship_runtime proto "$tool" | rg -vFf <(ship_runtime proto /usr/bin/bash /usr/bin/cat /usr/bin/sort /usr/bin/ln /usr/bin/mv))
    require \"test/runtime\"
    dir \"etc/udev\" mode=\"0755\"
    file \"usr/libexec/test-hwdb\" mode=\"0755\"
    file \"usr/lib/udev/hwdb.d/test.hwdb\" mode=\"0644\"
    trigger \"hwdb\" {
        run \"usr/libexec/test-hwdb\"
        watch \"usr/lib/udev/hwdb.d/*.hwdb\"
        output \"etc/udev/hwdb.bin\"
    }
"
"$cps" image create --root image --repo repo --trust-root repo/trust/1.json

"$cps" install --root image -n --save-plan plan.json test/index test/a > /dev/null
if (( ${#confined[@]} )) && "${confined[@]}" "$cps" apply --root image plan.json 2> fail.log; then
    echo 'Bubblewrap ran under Landlock, so this test confines nothing' >&2
    exit 1
fi
if ! CPS_TEST_SECRET=1 landlock apply --root image plan.json 2> fail.log; then
    cat fail.log >&2
    if rg -q 'Landlock is unavailable|takes Landlock version' fail.log; then
        echo 'Skipping: this kernel lacks Landlock scopes' >&2
        exit 0
    fi
    exit 1
fi
items=image/usr/share/test-items
test "$(cat $items/cache/index)" = alpha
test "$(readlink $items/cache/nested/link)" = ../index
test "$(wc -l < $items/runs)" -eq 1
if pgrep -x sleep; then
    echo 'a process outlived its handler' >&2
    exit 1
fi
test ! -e image/usr/lib/sysimage/cps/stage/triggers
"$cps" verify --root image --pristine
inode=$(stat -c %i $items)

# Each failure leaves the image as the handler found it, and pending.
"$cps" install --root image -n --save-plan plan.json test/b > /dev/null
mkdir image/etc
refused() {
    echo "$1" > image/etc/mode
    if landlock resume --root image 2> fail.log; then
        echo "expected the $1 handler to fail" >&2
        exit 1
    fi
    rg -F -- "$2" fail.log
    test "$(cat $items/cache/index)" = alpha
    test "$(cat $items/a.item)" = alpha
    test "$(stat -c %a $items/a.item)" = 644
    test ! -e $items/undeclared
    test "$(stat -c %i $items)" = "$inode"
}
echo fail > image/etc/mode
if landlock apply --root image plan.json 2> fail.log; then
    echo 'expected the handler to fail' >&2
    exit 1
fi
rg -F 'failed with exit status: 42' fail.log
refused undeclared 'wrote usr/share/test-items/undeclared'
refused chmod 'wrote usr/share/test-items/a.item'
refused remove 'removed usr/share/test-items/a.item'
refused hang 'did not finish within 2 seconds'
if pgrep -x sleep; then
    echo 'a handler process outlived its timeout' >&2
    exit 1
fi

# Killing CPS while the handler runs ends the handler, and recovery first
# returns the directory that the copy replaced.
echo hang > image/etc/mode
landlock resume --root image 2> fail.log &
until pgrep -x sleep > /dev/null; do sleep 0.05; done
test "$(stat -c %i $items)" != "$inode"
kill -KILL "$(pgrep -o -x cps)" # The other one supervises the handler.
wait || true
for _ in {1..40}; do pgrep -x sleep > /dev/null || break; sleep 0.05; done
if pgrep -x sleep; then
    echo 'a handler outlived CPS' >&2
    exit 1
fi
test "$(stat -c %i $items)" != "$inode"
rm image/etc/mode
cp -a image crashed
landlock resume --root image
test "$(stat -c %i $items)" = "$inode"
printf 'alpha\nbravo\n' | cmp - $items/cache/index
test "$(wc -l < $items/runs)" -eq 2
"$cps" verify --root image
"$cps" verify --root crashed > /dev/null || true
landlock abort --root crashed
test "$(cat crashed/usr/share/test-items/cache/index)" = alpha
test ! -e crashed/usr/share/test-items/b.item
"$cps" verify --root crashed

# Landlock does not cover metadata. The final check catches managed paths.
"$cps" remove --root image -n --save-plan plan.json test/b > /dev/null
echo outside > image/etc/mode
if landlock apply --root image plan.json 2> fail.log; then
    echo 'a handler changed the mode of a packaged file' >&2
    exit 1
fi
rg -F 'left an inconsistent image' fail.log
rm image/etc/mode
chmod 0755 image/usr/libexec/test-index
landlock resume --root image
"$cps" verify --root image
"$cps" image create --root mounted --repo repo --trust-root repo/trust/1.json
"$cps" install --root mounted -y test/filesystem > /dev/null
"$cps" install --root mounted -n --save-plan plan.json test/hwdb > /dev/null
touch mounted/dev/null
mount --bind /dev/null mounted/dev/null
"${confined[@]}" "$cps" apply --root mounted plan.json 2> fail.log && exit 1
rg -F 'offline image contains a mounted path' fail.log || { cat fail.log >&2; exit 1; }
mount --rbind /proc mounted/proc
landlock apply --root mounted plan.json
"$tool" --root=mounted query test:cps:device | rg -Fx 'CPS_TEST=found'
umount -l mounted/proc mounted/dev/null
rm mounted/dev/null
"$cps" verify --root mounted --pristine
echo 'Verified triggers confined without namespaces or mounts'
