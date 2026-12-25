#!/bin/sh
# Verify a package on a running system, then install an edited build of it,
# upgrade around it, and return to the published package.
set -eu
bb=/bin/busybox
export PATH=/usr/bin:/bin
trap 'echo "CPS_VM_REBUILD: failed"; $bb poweroff -f' EXIT

greeting() { $bb cat /usr/share/hello/greeting; }
installed() { cps list | $bb grep -F "$1"; }

$bb cp /repository/catalog-1.0.0-0 /repository/current
for name in canopa tools; do
    cps publisher add --url "file:///rebuild/$name-www/" --tuf-root "/rebuild/$name.tuf-root.json" \
        --trust-root "/rebuild/$name.trust.json" "$name"
done
cps install --yes demo/hello-docs
test "$(greeting)" = hello
cps rebuild demo/hello
echo 'CPS_VM_REBUILD: verified the installed package as cps-build'

$bb cat > /run/editor <<'SH'
#!/bin/sh
echo bonjour > greeting
SH
$bb chmod +x /run/editor
EDITOR=/run/editor cps rebuild --edit --install --yes demo/hello
test "$(greeting)" = bonjour
installed 'cps://local/demo/hello@1.0.0-1.1'
installed 'cps://local/demo/hello-docs@1.0.0-1.1'
cps verify --root /
cps upgrade --no-refresh --dry-run | $bb grep -Fx 'Nothing to do.'
test "$($bb stat -c %a /volume/@captures/repositories/local/private.der)" = 600

$bb mv /rebuild/canopa-www /rebuild/canopa-older
$bb mv /rebuild/canopa-newer /rebuild/canopa-www
cps upgrade --yes 2>&1 | $bb tee /run/upgrade
$bb grep -F 'demo/hello 1.0.0-1.1 was built on this machine, and canopa has 2.0.0-0.' /run/upgrade
test "$(greeting)" = bonjour
$bb rm -r /var/lib/cps/rebuild/demo/hello
EDITOR=/run/editor cps rebuild --edit --install --yes demo/hello
installed 'cps://local/demo/hello@2.0.0-0.2'
echo 'CPS_VM_REBUILD: installed edited builds of two versions'

cps install --yes cps://canopa/demo/hello cps://canopa/demo/hello-docs
test "$(greeting)" = hello
installed 'cps://canopa/demo/hello@2.0.0-0'
cps verify --root /
echo 'CPS_VM_REBUILD: returned to the published package'
trap - EXIT
exec $bb poweroff -f
