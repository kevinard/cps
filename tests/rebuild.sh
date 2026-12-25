#!/usr/bin/env bash
# `cps rebuild`: reproduce packages from a synced mirror, report the ones that
# differ, and build an edited recipe.
set -euo pipefail
export LC_ALL=C
umask 022

project=$(cd -- "$(dirname -- "$0")/.." && pwd)
cps=$(realpath -- "${CPS_TEST_BINARY:-$project/target/debug/cps}")
work=$(mktemp -d "${TMPDIR:-/tmp}/cps-rebuild.XXXXXX")
trap 'rm -rf -- "$work"' EXIT
cd -- "$work"
export XDG_CACHE_HOME="$work/cache" XDG_DATA_HOME="$work/data"

arch=$(uname -m)
bash "$project/tests/seed-rebuild.sh" "$cps" "$work" > /dev/null

# A newer toolchain that cannot build. Checks must use the pinned one.
pinned=$(cat tools/repo/current)
publish_tools() {
    "$cps" manifest generate --proto proto --publisher tools --version "$1" \
        --arch "$arch" build/tools > tools.kdl
    "$cps" publish manifests --repo tools/repo --proto proto --key tools/keys/catalog.der \
        tools.kdl > /dev/null
}
mv proto/usr/bin/install install
printf 'broken\n' > proto/usr/bin/install
publish_tools 2.0.0-0

# The image reads both publishers from mirrors, so a rebuild fetches everything.
cat > image.kdl <<'KDL'
schema-version 1 kind="image-config"
KDL
for name in canopa tools; do
    mkdir "$name-www"
    "$cps" repo deploy --workspace "$name" --output "$work/$name-www" > /dev/null
    "$cps" repo sync --repo "$name-cache" --tuf-root "$name/tuf-root.json" \
        --trust-root "$name/repo/trust/1.json" --url "file://$work/$name-www/" \
        --index-only > /dev/null
    cat >> image.kdl <<KDL
publisher "$name" {
    repository "$name-cache"
    trust-root "$name/repo/trust/1.json"
}
KDL
done
"$cps" image create --root image --config image.kdl
"$cps" install --root image --yes demo/hello-docs demo/random > /dev/null

rebuild() { "$cps" rebuild --root image "$@"; }

# The mirror has dropped the toolchain that built the package.
if rebuild demo/hello 2> dropped.log; then exit 1; fi
grep -F "was built with catalog $pinned of tools, which must still be available" dropped.log
"$cps" repo deploy --workspace tools --output "$work/tools-www" --retain-catalog "$pinned" > /dev/null

rebuild demo/hello | tee match.log
grep -Fx 'cps://canopa/demo/hello@1.0.0-1 matches: 2 files rebuilt identically' match.log

rc=0
rebuild --output random demo/random > differs.log || rc=$?
test "$rc" = 3
grep -F 'cps://canopa/demo/random@1.0.0-0 differs: ' differs.log
test -s random/proto/usr/share/random

# Edits start from the published recipe, stay for every package it builds, and
# build with the current toolchain.
mv install proto/usr/bin/install
publish_tools 3.0.0-0
"$cps" repo deploy --workspace tools --output "$work/tools-www" > /dev/null
cat > editor <<'SH'
#!/bin/sh
set -eu
case $1 in
    --first)
        printf 'bonjour\n' > greeting
        # New sources take their size and digest from the recipe directory.
        ;;
esac
shift
grep -q 'version "1.0.0-1"' "$1"
SH
chmod +x editor
SUDO_EDITOR="$work/editor --first" rebuild --edit --output edited demo/hello | tee edited.log
grep -Fx 'Built cps://local/demo/hello@1.0.0-1.1' edited.log
grep -Fx 'Built cps://local/demo/hello-docs@1.0.0-1.1' edited.log
test "$(cat edited/proto/usr/share/hello/greeting)" = bonjour
grep -F 'require "demo/hello" version="=1.0.0-1.1"' edited/manifests/demo/hello-docs.kdl
SUDO_EDITOR="$work/editor --again" rebuild --edit --output again demo/hello-docs > /dev/null
test "$(cat again/proto/usr/share/hello/greeting)" = bonjour
echo 'Rebuilt, compared, and edited packages'
