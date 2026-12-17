#!/bin/sh
# Verify a CI release signature (wicket's format: <artifact>.sig) against a pinned public key.
#   deploy/verify-release.sh <pinned-release-signing.pub> <artifact-file> <artifact-file.sig> [expected-artifact-name]
# The pinned key may be an Ed25519 SubjectPublicKeyInfo PEM (openssl pkey -pubout) or one line of
# base64url raw 32-byte public key (mf release pubkey). Checks the signature's key is the pinned
# key, the artifact's sha256 matches both the signature and its claims, the Ed25519 signature over
# "wicket-ci-release-v1\0" ++ the payload bytes, and that the claims name the artifact. Prints one
# line on success; exits nonzero naming what failed. Needs openssl (1.1.1+), base64, sha256sum, sed.
set -eu
[ $# -ge 3 ] && [ $# -le 4 ] || { echo "usage: $0 <pubkey.pub> <artifact> <artifact.sig> [name]" >&2; exit 2; }
pub=$1 artifact=$2 sigfile=$3
name=${4:-$(basename "$artifact")}
fail() { echo "verify-release: $*" >&2; exit 1; }
[ -f "$pub" ] || fail "pinned key $pub is not a file"
[ -f "$artifact" ] || fail "artifact $artifact is not a file"
[ -f "$sigfile" ] || fail "signature $sigfile is not a file"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# The signature JSON is one compact line (key order alphabetical).
field() {
  sed -n 's/.*"'"$1"'":"\([^"]*\)".*/\1/p' "$sigfile" | head -n 1
}
alg=$(field alg); key=$(field key); payload=$(field payload); said_sha=$(field sha256); sig=$(field sig)
[ "$alg" = ed25519 ] || fail "unsupported algorithm '$alg' (expected ed25519)"
[ -n "$key" ] && [ -n "$payload" ] && [ -n "$said_sha" ] && [ -n "$sig" ] || fail "signature $sigfile is missing key/payload/sha256/sig"

# The pinned public key, as raw base64url, must be the key the signature names.
der_len=$(openssl pkey -pubin -in "$pub" -outform DER 2>/dev/null | wc -c | tr -d ' ')
[ "$der_len" = 44 ] || fail "pinned key $pub is not an Ed25519 SubjectPublicKeyInfo"
pinned=$(openssl pkey -pubin -in "$pub" -outform DER 2>/dev/null | tail -c 32 | base64 | tr -d '\r\n' | tr '+/' '-_' | tr -d '=')
[ "$pinned" = "$key" ] || fail "signature is by key $key, not the pinned key $pinned"

actual=$(sha256sum "$artifact" | cut -d' ' -f1)
[ "$said_sha" = "$actual" ] || fail "$name: sha256 $actual, the release signature says $said_sha"

b64url() {
  s=$(tr '_-' '/+')
  case $(( ${#s} % 4 )) in 2) s="$s==" ;; 3) s="$s=" ;; esac
  printf '%s' "$s" | base64 -d
}
printf '%s' "$payload" | b64url > "$tmp/payload"
printf '%s' "$sig" | b64url > "$tmp/sig"
{ printf 'wicket-ci-release-v1\0'; cat "$tmp/payload"; } > "$tmp/msg"
if ! openssl pkeyutl -verify -pubin -inkey "$pub" -rawin -in "$tmp/msg" -sigfile "$tmp/sig" >/dev/null 2>&1; then
  fail "$name: the Ed25519 signature does not verify with the pinned key"
fi

claim() { sed -n 's/.*"'"$1"'":"\([^"]*\)".*/\1/p' "$tmp/payload" | head -n 1; }
claim_art=$(claim artifact); claim_sha=$(claim sha256); claim_v=$(sed -n 's/.*"v":\([0-9][0-9]*\).*/\1/p' "$tmp/payload" | head -n 1)
[ "$claim_v" = 1 ] || fail "release signature: unsupported claims version '$claim_v'"
[ "$claim_art" = "$name" ] || fail "release signature is for artifact '$claim_art', not $name"
[ "$claim_sha" = "$actual" ] || fail "$name: the signature's claims say sha256 $claim_sha, the file is $actual"
commit=$(claim commit)
echo "verified $name ($actual; commit ${commit:-?})"
