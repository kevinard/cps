#!/usr/bin/env bash
set -euo pipefail
umask 077

project=$(cd -- "$(dirname -- "$0")/.." && pwd)
export CPS_BIN=${CPS_BIN:-$project/target/debug/cps}
tuf_fixture=${CPS_TUF_FIXTURE:-$project/target/debug/examples/tuf-fixture}
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
cd "$work"

mkdir -p keys public proto
openssl genpkey -algorithm ED25519 -outform DER -out publisher-private.der
"$CPS_BIN" repo trust init --repo repo --publisher canopa --key publisher-private.der >/dev/null
cp repo/trust/1.json trust-root.json

publish() {
    printf '%s\n' "$1" > proto/example
    "$CPS_BIN" manifest generate --proto proto --publisher canopa --version "$1.0.0-0" \
        example > manifest.kdl
    "$CPS_BIN" publish manifests --repo repo --proto proto --key publisher-private.der manifest.kdl
}

publish 1
"$CPS_BIN" repo export --repo repo --trust-root trust-root.json --output export
"$tuf_fixture" export seed 1
for role in targets snapshot timestamp; do cp seed/fixture-key.der "keys/$role.pem"; done

sync_mirror() {
    "$CPS_BIN" repo sync --repo cache --tuf-root seed/root.json --trust-root trust-root.json \
        --metadata "file://$work/public/metadata/" --targets "file://$work/public/targets/" \
        --require-catalog "$(cat repo/current)"
}
deploy() {
    "$CPS_BIN" repo deploy --repo repo --output public --tuf-root seed/root.json \
        --trust-root trust-root.json --key-dir keys --catalog "$(cat repo/current)"
}
for version in 1 2 3; do
    if [[ $version != 1 ]]; then publish "$version"; fi
    deploy
    sync_mirror
    jq -e '.signed.targets | keys == ["current", "publisher", "trust-root.json"]' \
        "public/metadata/$version.targets.json"
    jq -e '.signed.meta | keys == ["objects.json", "targets.json"]' \
        "public/metadata/$version.snapshot.json"
    jq -e '.signed.targets | keys == ["objects.index.zst"]' \
        "public/metadata/$version.objects.json"
done
state=repo/.tuf-publication.json
jq -e '.format == 1 and .version == 3' "$state"
cp "$state" signer-state.json
cp public/metadata/timestamp.json timestamp.json
for filter in 'del(.format)' '.format = 2'; do
    jq "$filter" signer-state.json > "$state"
    if deploy > deploy.log 2>&1; then
        echo 'The mirror signer accepted an unsupported state format' >&2
        exit 1
    fi
    grep -F 'invalid publication record' deploy.log
    cmp public/metadata/timestamp.json timestamp.json
done
cat signer-state.json > "$state"
"$CPS_BIN" image create --root image --repo cache --trust-root trust-root.json
"$CPS_BIN" install --root image -n --save-plan plan.json example
"$CPS_BIN" apply --root image plan.json
grep -Fx 3 image/example
"$CPS_BIN" verify --root image
