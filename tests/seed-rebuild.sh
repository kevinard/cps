#!/usr/bin/env bash
# Publish the packages that the `cps rebuild` tests use to a new directory:
#   tools/   the publisher of a small toolchain
#   canopa/  demo/hello and demo/hello-docs from one recipe, and demo/random,
#            which changes with every build
# canopa/newer names a later catalog with demo/hello 2.0.0-0.
set -euo pipefail
export LC_ALL=C
umask 022

cps=$1
mkdir -p -- "$2"
cd -- "$2"
arch=$(uname -m)
sha() { sha256sum -- "$1" | cut -d' ' -f1; }
openssl genpkey -algorithm ED25519 -outform DER -out builder.der
openssl pkey -inform DER -in builder.der -pubout -outform DER -out builder-public.der

for name in canopa tools; do "$cps" repo init --publisher "$name" --output "$name" > /dev/null; done

# A toolchain with a shell and a few utilities from the worker.
copy_elf() {
    local source=$1 path=$2 library
    install -D -m755 -- "$source" "proto/$path"
    while IFS= read -r library; do
        [[ -e proto/${library#/} ]] || install -D -m755 -- "$library" "proto/${library#/}"
    done < <(ldd "$source" | awk '$2 == "=>" && $3 ~ /^\// { print $3 } $1 ~ /^\// { print $1 }')
}
copy_elf "$(command -v bash)" bin/sh
for tool in cat install; do copy_elf "$(command -v "$tool")" "usr/bin/$tool"; done
"$cps" manifest generate --proto proto --publisher tools --version 1.0.0-0 \
    --arch "$arch" build/tools > tools.kdl
"$cps" publish manifests --repo tools/repo --proto proto --key tools/keys/catalog.der \
    tools.kdl > /dev/null

# A recipe with two outputs, one of which requires the other's exact version,
# and a recipe whose output changes with every build.
mkdir recipe
printf 'hello\n' > recipe/greeting
cat > recipe/hello.kdl <<'KDL'
schema-version 1 kind="package-manifest"
package "demo/hello" publisher="canopa" {
    file "usr/share/hello/greeting" mode="0644"
}
KDL
cat > recipe/docs.kdl <<'KDL'
schema-version 1 kind="package-manifest"
package "demo/hello-docs" publisher="canopa" {
    require "demo/hello" version="={version}"
    file "usr/share/doc/hello" mode="0644"
}
KDL
cat > recipe/random.kdl <<'KDL'
schema-version 1 kind="package-manifest"
package "demo/random" publisher="canopa" {
    file "usr/share/random" mode="0644"
}
KDL
toolchain() {
    cat <<KDL
    toolchain solver="sat-v2" {
        publisher "tools" catalog-sha256="$(cat tools/repo/current)" key-sha256="$(sha tools/repo/trust/1.json)"
        package "build/tools"
    }
KDL
}
cat > recipe/hello.build.kdl <<KDL
schema-version 1 kind="build-recipe"
build architecture="$arch" epoch=1700000000 {
$(toolchain)
    version "1.0.0-1"
    manifest "hello.kdl" sha256="$(sha recipe/hello.kdl)"
    manifest "docs.kdl" sha256="$(sha recipe/docs.kdl)"
    source "greeting" size=$(wc -c < recipe/greeting) sha256="$(sha recipe/greeting)"
    script """
    install -D -m644 "\$CPS_SOURCES/greeting" "\$DESTDIR/usr/share/hello/greeting"
    install -D -m644 "\$CPS_SOURCES/greeting" "\$DESTDIR/usr/share/doc/hello"
    """
}
KDL
sed 's/version "1.0.0-1"/version "2.0.0-0"/' recipe/hello.build.kdl > recipe/newer.build.kdl
cat > recipe/random.build.kdl <<KDL
schema-version 1 kind="build-recipe"
build architecture="$arch" epoch=1700000000 {
$(toolchain)
    version "1.0.0-0"
    manifest "random.kdl" sha256="$(sha recipe/random.kdl)"
    script """
    install -d "\$DESTDIR/usr/share"
    cat /proc/sys/kernel/random/uuid > "\$DESTDIR/usr/share/random"
    """
}
KDL

cat > toolchain.kdl <<KDL
schema-version 1 kind="toolchain-config"
publisher "tools" {
    repository "tools/repo"
    trust-root "tools/repo/trust/1.json"
}
KDL
cat > canopa/repo/publish-policy.kdl <<KDL
schema-version 1 kind="publish-policy"
publisher "canopa" archive-build-inputs=#true require-source-archives=#true {
    builder-key "$PWD/builder-public.der"
    approve "demo/hello" version="1.0.0-1" sha256="$(sha recipe/hello.build.kdl)"
    approve "demo/hello-docs" version="1.0.0-1" sha256="$(sha recipe/hello.build.kdl)"
    approve "demo/hello" version="2.0.0-0" sha256="$(sha recipe/newer.build.kdl)"
    approve "demo/hello-docs" version="2.0.0-0" sha256="$(sha recipe/newer.build.kdl)"
    approve "demo/random" version="1.0.0-0" sha256="$(sha recipe/random.build.kdl)"
}
KDL
for name in hello random newer; do
    if [[ $name == newer ]]; then cp canopa/repo/current older; fi
    "$cps" source fetch --from recipe --cache publisher-sources "recipe/$name.build.kdl" > /dev/null
    "$cps" build --toolchain-config toolchain.kdl --source-cache publisher-sources \
        --key builder.der --output "$name.bundle" "recipe/$name.build.kdl" > /dev/null
    "$cps" publish bundle --repo canopa/repo --key canopa/keys/catalog.der --builder-key builder-public.der \
        --recipe-sha256 "$(sha "recipe/$name.build.kdl")" --source-cache publisher-sources \
        "$name.bundle" > /dev/null
done
mv canopa/repo/current canopa/newer
mv older canopa/repo/current
