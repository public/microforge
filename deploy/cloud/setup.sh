#!/bin/sh
# Install the latest signed mf in a Claude Code cloud session (mf-smm): a setup script can't send a
# token, so this downloads the newest mf-main build CI signed from /api/cli/mf and its signature
# from /api/cli/mf.sig, verifies the signature against the pinned release public key below, and
# installs the binary. It never installs whatever binary the server happens to run.
#
#   MF_URL=https://home1.local:20000 sh setup.sh
#
# MF_URL is the forge; INSTALL_DIR defaults to ~/.local/bin; MF_CA_FILE names a CA bundle if the
# forge uses a private certificate. Needs curl, openssl (1.1.1+), base64, sha256sum, sed and grep.
set -eu
: "${MF_URL:?set MF_URL to the forge, e.g. https://home1.local:20000}"
base=${MF_URL%/}
install_dir=${INSTALL_DIR:-$HOME/.local/bin}
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

fetch() {
  if [ -n "${MF_CA_FILE:-}" ]; then
    curl -fsS --cacert "$MF_CA_FILE" "$base/api/cli/$1" -o "$2"
  else
    curl -fsS "$base/api/cli/$1" -o "$2"
  fi
}
fetch mf "$tmp/mf"
fetch mf.sig "$tmp/mf.sig"
fetch mf.sha256 "$tmp/mf.sha256"

# The pinned CI release public key (deploy/release-signing.pub, Ed25519 SubjectPublicKeyInfo PEM).
cat > "$tmp/release-signing.pub" <<'EOF_RELEASE_PUBKEY'
-----BEGIN PUBLIC KEY-----
MCowBQYDK2VwAyEAYDze3tMjqRBkdFPoOLEP0As0vuSepYt5neWC7aU/lhI=
-----END PUBLIC KEY-----
EOF_RELEASE_PUBKEY

# Verify the release signature: key is the pinned key, mf's sha256 matches the signature and its
# claims, the Ed25519 signature over "wicket-ci-release-v1\0" ++ payload verifies, and the claims
# say this is repo microforge's mf built on main in the CI environment.
fail() { echo "mf setup: $*" >&2; exit 1; }
field() { sed -n 's/.*"'"$1"'":"\([^"]*\)".*/\1/p' "$tmp/mf.sig" | head -n 1; }
alg=$(field alg); key=$(field key); payload=$(field payload); said_sha=$(field sha256); sig=$(field sig)
[ "$alg" = ed25519 ] || fail "unsupported signature algorithm '$alg'"
[ -n "$key" ] && [ -n "$payload" ] && [ -n "$said_sha" ] && [ -n "$sig" ] || fail "mf.sig is missing a field"
der_len=$(openssl pkey -pubin -in "$tmp/release-signing.pub" -outform DER 2>/dev/null | wc -c | tr -d ' ')
[ "$der_len" = 44 ] || fail "the pinned release key is not an Ed25519 SubjectPublicKeyInfo"
pinned=$(openssl pkey -pubin -in "$tmp/release-signing.pub" -outform DER 2>/dev/null | tail -c 32 | base64 | tr -d '\r\n' | tr '+/' '-_' | tr -d '=')
[ "$pinned" = "$key" ] || fail "mf.sig is by key $key, not the pinned release key $pinned"
actual=$(sha256sum "$tmp/mf" | cut -d' ' -f1)
[ "$said_sha" = "$actual" ] || fail "mf: sha256 $actual, the release signature says $said_sha"
b64url() {
  s=$(tr '_-' '/+')
  case $(( ${#s} % 4 )) in 2) s="$s==" ;; 3) s="$s=" ;; esac
  printf '%s' "$s" | base64 -d
}
printf '%s' "$payload" | b64url > "$tmp/payload"
printf '%s' "$sig" | b64url > "$tmp/sig"
{ printf 'wicket-ci-release-v1\0'; cat "$tmp/payload"; } > "$tmp/msg"
openssl pkeyutl -verify -pubin -inkey "$tmp/release-signing.pub" -rawin -in "$tmp/msg" -sigfile "$tmp/sig" >/dev/null 2>&1 || fail "mf.sig does not verify with the pinned release key"
claim() { sed -n 's/.*"'"$1"'":"\([^"]*\)".*/\1/p' "$tmp/payload" | head -n 1; }
[ "$(claim artifact)" = mf ] || fail "the release signature is for $(claim artifact), not mf"
[ "$(claim sha256)" = "$actual" ] || fail "the signature's claims disagree on mf's sha256"
[ "$(claim repo)" = microforge ] || fail "the release signature is for repo $(claim repo), not microforge"
[ "$(claim ref)" = refs/heads/main ] || fail "the release signature is for ref $(claim ref), not main"
[ "$(sed -n 's/.*"v":\([0-9][0-9]*\).*/\1/p' "$tmp/payload" | head -n 1)" = 1 ] || fail "unsupported release claims version"
# The endpoint's sha256 agrees with the verified binary.
grep -q "^$actual  mf$" "$tmp/mf.sha256" || fail "the endpoint's mf.sha256 does not match the verified binary"
mkdir -p "$install_dir"
install -m 0755 "$tmp/mf" "$install_dir/mf"
"$install_dir/mf" --version
echo "installed mf ($actual, commit $(claim commit), key $pinned) at $install_dir/mf"
