#!/usr/bin/env bash
set -euo pipefail
umask 077

fail() { printf '%s\n' "$*" >&2; exit 1; }

[[ ($# == 1 || $# == 2) && $1 =~ ^[a-z0-9][a-z0-9._-]*$ ]] ||
    fail 'Expected PUBLISHER [CATALOG_SHA256]'
publisher=$1
if [[ $# == 2 ]]; then
    [[ $2 =~ ^[0-9a-f]{64}$ ]] || fail 'Expected a 64-hex CATALOG_SHA256'
    expected_catalog=$2
else
    expected_catalog=
fi
mirror_url=${CPS_MIRROR_URL:?Set CPS_MIRROR_URL to the public HTTPS mirror URL}
invalid_url_chars='[[:space:][:cntrl:]`?#@]'
[[ $mirror_url =~ ^https://[^/]+(/.*)?$ && ! $mirror_url =~ $invalid_url_chars ]] ||
    fail 'Expected a public HTTPS mirror URL'
[[ $mirror_url == */ ]] || mirror_url+=/
mirror=$(realpath -e -- "${CPS_MIRROR_DIR:?Set CPS_MIRROR_DIR to the deployed mirror directory}")
repo=$(realpath -e -- "${CPS_RELEASE_REPO:?Set CPS_RELEASE_REPO to the publishing repository}")
[[ -d $repo && $repo != "$mirror" && $repo != "$mirror/"* ]] ||
    fail 'Keep the publishing repository outside the public mirror'
deployed_record=$repo/.ci-deployed-catalog
[[ -f $deployed_record && ! -L $deployed_record ]] ||
    fail 'Missing completed deployment record (.ci-deployed-catalog) in CPS_RELEASE_REPO'
catalog=$(cat "$deployed_record")
[[ $catalog =~ ^[0-9a-f]{64}$ ]] || fail 'Invalid deployed catalog record (.ci-deployed-catalog)'
if [[ -n $expected_catalog && $expected_catalog != "$catalog" ]]; then
    fail "Catalog $expected_catalog does not match the deployed catalog $catalog"
fi
[[ -f $repo/catalogs/$catalog && ! -L $repo/catalogs/$catalog ]] ||
    fail "Deployed catalog $catalog is missing from $repo/catalogs"
printf '%s  %s\n' "$catalog" "$repo/catalogs/$catalog" | sha256sum --check --status ||
    fail "Deployed catalog $catalog failed integrity check in $repo/catalogs"
root=$(realpath -e -- "${CPS_MIRROR_TUF_ROOT:?Set CPS_MIRROR_TUF_ROOT to the trusted root JSON}")
key=$(realpath -e -- "${CPS_MIRROR_TRUST_ROOT:?Set CPS_MIRROR_TRUST_ROOT to the trusted publisher trust root}")
signer=$(realpath -e -- "${CPS_RELEASE_NOTES_SIGNING_KEY:?Set CPS_RELEASE_NOTES_SIGNING_KEY to the OpenSSH signing key}")
for file in "$root" "$key" "$signer"; do
    [[ -f $file && $file != "$mirror/"* ]] ||
        fail 'Keep the trusted inputs and release notes signing key outside the public mirror'
done
[[ -f $mirror/publisher.json && ! -L $mirror/publisher.json ]] || fail 'Missing deployed publisher.json'

stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT
cp -- "$root" "$stage/root.json"
cp -- "$key" "$stage/trust-root.json"
cp -- "$mirror/publisher.json" "$stage/publisher.json"
descriptor=$stage/publisher.json
[[ $(stat -c %s -- "$descriptor") -le 2097152 ]] || fail 'Deployed publisher.json exceeds the CPS size limit'
jq -e --arg publisher "$publisher" \
    '.schema_version == 1 and .kind == "publisher-bootstrap" and .publisher == $publisher' "$descriptor" >/dev/null ||
    fail 'The deployed descriptor names a different publisher or schema'
jq -er '.tuf_root' "$descriptor" | base64 -d | cmp -s -- "$stage/root.json" - ||
    fail 'The deployed descriptor has a different TUF root'
jq -er '.trust_root' "$descriptor" | base64 -d | cmp -s -- "$stage/trust-root.json" - ||
    fail 'The deployed descriptor has a different publisher trust root'

root_hash=$(sha256sum < "$stage/root.json")
trust_hash=$(sha256sum < "$stage/trust-root.json")
# Root key fingerprints are the SHA-256 of each raw Ed25519 key, as accepted
# by `cps publisher add --expect-root-key`.
root_keys=$(python3 -I -c '
import hashlib, json, sys, base64
envelope = json.load(open(sys.argv[1], "rb"))
root = json.loads(base64.b64decode(envelope["signed"], validate=True))
if root.get("publisher") != sys.argv[2]:
    sys.exit("The trusted trust root names a different publisher")
for key in root["root_keys"]:
    print(hashlib.sha256(bytes.fromhex(key)).hexdigest())
' "$stage/trust-root.json" "$publisher") || fail 'Cannot read the trusted publisher trust root'
[[ -n $root_keys ]] || fail 'The trusted trust root has no root keys'
notes=$stage/release-notes.md
{
    printf '## CPS mirror release\n\n'
    printf '%s\n' '```text'
    printf 'Publisher: %s\nMirror: %s\nCatalog SHA-256: %s\n' "$publisher" "$mirror_url" "$catalog"
    printf 'TUF root SHA-256: %s\nTrust root SHA-256: %s\n' "${root_hash%% *}" "${trust_hash%% *}"
    while IFS= read -r fingerprint; do
        printf 'Root key SHA-256: %s\n' "$fingerprint"
    done <<< "$root_keys"
    printf '%s\n\n' '```'
    printf '%s\n' 'Verify the attached release-notes.md and its signature with your trusted CPS release notes signing key before accepting these fingerprints.'
} > "$notes"

public_key=$(ssh-keygen -y -f "$signer" </dev/null)
[[ $public_key == 'ssh-ed25519 '* ]] || fail 'Expected an Ed25519 release notes signing key'
ssh-keygen -Y sign -f "$signer" -n cps-release-notes "$notes" </dev/null

tag=cps-mirror-$catalog
if ! release=$(gh release view "$tag" --json isDraft,assets 2>/dev/null); then
    gh release create "$tag" --draft --latest=false --target "${GITHUB_SHA:?Set the release commit SHA}" \
        --title "CPS $publisher catalog ${catalog:0:12}" --notes-file "$notes"
    release='{"isDraft":true,"assets":[]}'
fi
draft=$(jq -r '.isDraft' <<< "$release")
mkdir "$stage/previous"
for asset in release-notes.md release-notes.md.sig; do
    if jq -e --arg asset "$asset" 'any(.assets[]; .name == $asset)' <<< "$release" >/dev/null; then
        gh release download "$tag" --pattern "$asset" --dir "$stage/previous"
        cmp -s -- "$stage/$asset" "$stage/previous/$asset" || fail "Conflicting release asset $asset for $tag"
    else
        [[ $draft == true ]] || fail "The published release $tag is missing $asset"
        gh release upload "$tag" "$stage/$asset"
    fi
done
if [[ $draft == true ]]; then
    gh release edit "$tag" --draft=false --latest=false --notes-file "$notes"
fi

printf 'Signed mirror release notes available for %s\n' "$tag"
