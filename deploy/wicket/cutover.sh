#!/bin/sh
# Move the forge into wicket (mf-7b2.10): sudo sh deploy/wicket/cutover.sh [--dry-run | --rollback]
# Reads cutover.env beside it (see cutover.env.example: every value required). --dry-run prints
# every command and runs none. Steps, each checked before the next:
#   1. preflight: inputs, wicket's build, the prepared program, the old forge answering
#   2. stop the old forge and its timers (pushes are refused from here on)
#   3. final backup of the old forge, handed to the new user
#   4. names.public (mf's standing name gets a host port from 20000-20999), and home1's address
#   5. restore it into mf's kept volume (a one-off box in zone mf, pinned to home1)
#   6. install mf as a wicket standing program (and its deploy timer) for the new user
#   7. approve mf's public name, read its host port; fetch mf's certificate; mf answers over HTTPS
#   8. repoint the clones at https://$MF_HOST:<port>
#   9. this host's mf client (one that knows MF_CA_FILE), and the new user's MF_URL and git helper
# --rollback stops mf in wicket and starts the old forge again. Anything pushed to mf in wicket
# since step 6 exists only in its volume: take a backup there first (mf backup now).
set -eu
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../.." && pwd)
mode=${1:-run}
case "$mode" in run|--dry-run|--rollback) ;; *) echo "usage: $0 [--dry-run | --rollback]" >&2; exit 2 ;; esac
[ -f "$here/cutover.env" ] || { echo "cutover: no $here/cutover.env (copy cutover.env.example and fill it in)" >&2; exit 2; }
. "$here/cutover.env"
for v in OLD_USER OLD_ROOT NEW_USER PREPARED WICKET_NAMES_YAML PUBLIC_IPV4 MF_HOST CLONES; do
  eval "val=\${$v:-}"
  [ -n "$val" ] || { echo "cutover: $v is empty in cutover.env" >&2; exit 2; }
done

say() { printf '\n== %s\n' "$*"; }
run() {
  printf '  $ %s\n' "$*"
  [ "$mode" = --dry-run ] || sh -c "$*"
}
# Write stdin to a file (in a dry run, show it instead).
write() {
  if [ "$mode" = --dry-run ]; then printf '  > %s:\n' "$1"; sed 's/^/    /'; else cat > "$1"; fi
}
as_old() { run "runuser -u $OLD_USER -- env XDG_RUNTIME_DIR=/run/user/$(id -u "$OLD_USER") $*"; }
as_new() { run "runuser -u $NEW_USER -- env XDG_RUNTIME_DIR=/run/user/$(id -u "$NEW_USER") HOME=$new_home TMPDIR=$new_home/.cache/tmp $*"; }
new_home=$(getent passwd "$NEW_USER" | cut -d: -f6)
share=$new_home/.local/share/microforge/wicket
units=$new_home/.config/systemd/user
cert=$new_home/.config/microforge/mf-cert.pem

if [ "$mode" = --rollback ]; then
  say "rollback: stop mf in wicket, start the old forge"
  as_new "systemctl --user disable --now mf-wicket-deploy.timer mf-wicket.service"
  as_old "systemctl --user enable --now mf.service mf-deploy.timer mf-backup.timer"
  run "curl -fsS http://127.0.0.1:8470/healthz"
  echo "rolled back. Clones still point at https://$MF_HOST:<port>: set them back with git remote set-url."
  exit 0
fi

say "1. preflight"
[ "$mode" = --dry-run ] || [ "$(id -u)" = 0 ] || { echo "cutover: run as root (sudo)" >&2; exit 2; }
[ -f "$PREPARED/mf.yaml" ] && [ -x "$PREPARED/program/mf" ] || { echo "cutover: $PREPARED is not a prepared program (MF_DEPLOY_PREPARE_ONLY=1 deploy.sh)" >&2; exit 2; }
grep -q '^  digest: sha256:' "$PREPARED/mf.yaml" || { echo "cutover: $PREPARED/mf.yaml has no pinned digest" >&2; exit 2; }
[ -s "$WICKET_NAMES_YAML" ] || { echo "cutover: $WICKET_NAMES_YAML is empty or missing" >&2; exit 2; }
run "wicket manifest check --file $PREPARED/mf.yaml mf"
run "curl -fsS http://127.0.0.1:8470/healthz"
[ -e /etc/wicket/wicket.yaml ] && echo "  note: /etc/wicket/wicket.yaml exists; step 5 adds to it, it doesn't replace it"

say "2. stop the old forge"
as_old "systemctl --user disable --now mf-deploy.timer mf-backup.timer mf.service"

say "3. final backup of the old forge"
stage=$share/restore-$(date -u +%Y%m%dT%H%M%SZ)
run "mkdir -p $stage/packages"
# This commit's backup.sh, where the old user can read it; gzip, which a box can unpack.
out=$OLD_ROOT/../.microforge-cutover
run "mkdir -p $out && cp $repo/deploy/backup.sh $out/backup.sh && chown -R $OLD_USER $out"
as_old "env MF_ROOT=$OLD_ROOT MF_BACKUP_DIR=$out MF_BACKUP_KEEP=1 MF_BACKUP_FORMAT=gzip sh $out/backup.sh"
run "cp $out/mf-backup-*.tar.gz $stage/"
run "[ ! -d $OLD_ROOT/packages ] || cp -r $OLD_ROOT/packages/. $stage/packages/"
run "cp $repo/deploy/restore.sh $PREPARED/program/mf $stage/"
run "chown -R $NEW_USER $stage"

say "4. names.public for mf (a host port from its range; mf listens on 443 in its box)"
run "cat $WICKET_NAMES_YAML >> /etc/wicket/wicket.yaml"
run "wicket node set local --label publish=true --public-ipv4 $PUBLIC_IPV4"

say "5. restore into mf's kept volume (zone mf, volume mf-data, on home1)"
write "$stage/restore.yaml" <<EOF
program:
  name: mf-restore
  command: [sh, -c, "t=\$(ls /workspace/mf-backup-*.tar.*) && MF_BIN=/workspace/mf sh /workspace/restore.sh \$t /volumes/mf /workspace/packages && mv /volumes/mf/mf.toml /volumes/mf/mf.toml.host && ls /volumes/mf"]
placement:
  node_selector: { publish: "true" }
zone:
  name: mf
  volumes:
    - { name: mf-data, path: /volumes/mf, persist: node, keep: true }
  limits: { memory: 2g, cpus: 2, timeout: 30m }
EOF
run "chown $NEW_USER $stage/restore.yaml"
as_new "sg wicket-operators -c 'wicket run --node local --workdir $stage $stage/restore.yaml'"

say "6. mf as a standing program for $NEW_USER"
run "mkdir -p $units $share && cp $repo/deploy/wicket/mf-wicket-deploy.service $repo/deploy/wicket/mf-wicket-deploy.timer $units/"
run "install -m 755 $repo/deploy/wicket/deploy.sh $share/deploy.sh"
run "ln -sfn $PREPARED $share/current"
run "printf '%s\n' $(basename "$PREPARED") > $share/deployed"
run "chown -R $NEW_USER $units $share"
as_new "systemctl --user daemon-reload"
as_new "sg wicket-operators -c 'wicket program install --node home1 $PREPARED/mf.yaml'"

say "7. mf's public name, its port, its certificate, HTTPS"
json() { python3 -I -c "import json,sys; d=json.load(sys.stdin); $1"; }
if [ "$mode" = --dry-run ]; then
  port='<port>'
  run "wicket names approve <the ask for mf, from wicket pending --json>"
else
  id=
  for i in $(seq 90); do
    id=$(wicket pending --json | json "print(next((x['id'] for x in d if x.get('kind')=='name' and x.get('label')=='mf'), ''))")
    [ -n "$id" ] && break; sleep 2
  done
  [ -n "$id" ] || { echo "cutover: mf never asked for its public name (see wicket program list, and its log under programs/mf/logs)" >&2; exit 1; }
  run "wicket names approve $id"
  port=
  for i in $(seq 90); do
    port=$(wicket names list --json | json "print(next((str(x['target']['host_port']) for x in d if (x.get('agent') or {}).get('label')=='mf' and x.get('state')=='live' and (x.get('target') or {}).get('host_port')), ''))")
    [ -n "$port" ] && break; sleep 2
  done
  [ -n "$port" ] || { echo "cutover: mf's name went live with no host port (wicket names list)" >&2; exit 1; }
fi
url=https://$MF_HOST:$port
echo "  mf is at $url"
run "for i in \$(seq 60); do openssl s_client -connect $MF_HOST:$port -servername $MF_HOST </dev/null 2>/dev/null | openssl x509 > $cert.tmp 2>/dev/null && [ -s $cert.tmp ] && break; sleep 2; done; mv $cert.tmp $cert && chown $NEW_USER $cert"
run "openssl x509 -in $cert -outform der | sha256sum | cut -d' ' -f1"
run "curl -fsS --cacert $cert $url/livez"
run "printf 'MF_TOKEN_FILE=%s\nMF_URL=%s\nMF_CA_FILE=%s\n' $new_home/.config/microforge/agent-token $url $cert > $new_home/.config/microforge/deploy.env && chown $NEW_USER $new_home/.config/microforge/deploy.env"
as_new "systemctl --user enable --now mf-wicket-deploy.timer"

say "8. clones to $url"
for c in $CLONES; do
  owner=$(stat -c %U "$c")
  run "runuser -u $owner -- sh -c 'git -C $c remote set-url origin \$(git -C $c remote get-url origin | sed s#http://127.0.0.1:8470#$url#) && git -C $c config http.sslCAInfo $cert && git -C $c remote get-url origin'"
done

say "9. clients on this host: mf itself, and $NEW_USER's environment"
# The client must know MF_CA_FILE to trust mf's self-signed certificate.
run "install -m 755 $PREPARED/program/mf /usr/local/bin/mf"
prof=$new_home/.profile
run "sed -i -e 's#^export MF_URL=.*#export MF_URL=$url MF_CA_FILE=$cert#' -e 's#credential.http://127.0.0.1:8470.helper#credential.$url.helper#' $prof && grep -n 'MF_URL\\|credential' $prof"

say "done"
echo "Send the certificate's SHA-256 above to the wicket session (egress-private.json, wk-4os3u)."
echo "Rollback: sudo sh $0 --rollback"
