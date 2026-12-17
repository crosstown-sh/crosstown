#!/bin/sh
# Pipe a trusted Linux preview archive to this script inside a disposable Linux
# environment with Bash, tar, gzip and sha256sum. No desktop or SSH server needed.
set -eu
trial=$(mktemp -d)
cd "$trial"
umask 022
tar -xzf -
cd Crosstown
sha256sum -c SHA256SUMS
export HOME="$trial" XT_STATE_DIR="$trial/state" XT_CONFIG="$trial/targets.toml"
export PATH="$PWD/bin:/usr/bin:/bin"
unset XT_KEY
test "$(xt --version)" = "xt $1"
test "$(xtd --version)" = "xtd $1"
test "$(xt-tray --version)" = "xt-tray $1"
xt-tray --demo --check > "$trial/demo"
grep -F '2 running' "$trial/demo"
xt-tray --check > "$trial/new"
grep -F 'No targets configured' "$trial/new"
test ! -e "$XT_CONFIG"
test ! -L "$HOME/.local/bin/xt"
grep -F 'Link xt in ~/.local/bin' "$trial/new"
xt-tray --link-xt
test -L "$HOME/.local/bin/xt"
test "$("$HOME/.local/bin/xt" --version)" = "xt $1"
xt-tray --check | grep -F 'Remove this xt link'
case "$2" in
  arm64) other=x64; arch=x86_64 ;;
  x64) other=arm64; arch=aarch64 ;;
  *) exit 2 ;;
esac
# Exercise the CLI via the link. Simulate only the SSH platform reply.
mkdir "$HOME/.ssh" "$HOME/tools"
echo 'Host builder' > "$HOME/.ssh/config"
printf '#!/bin/sh\necho "Linux %s"\n' "$arch" > "$HOME/tools/ssh"
chmod 755 "$HOME/tools/ssh"
inspect_worker() {
  PATH="$HOME/tools:$PATH" "$HOME/.local/bin/xt" discover ssh --inspect builder --json > "$trial/discovery"
  grep -Fq "linux-$other" "$trial/discovery"
  grep -Eq '"worker"[[:space:]]*:[[:space:]]*"'"$1"'"' "$trial/discovery"
}
inspect_worker available
# Use the actual catalogue, then compare the effective capacity with its
# review and prove that a changed setting takes effect through the link.
xt connect local --name here --set slots=2 --set placement=automatic --dry-run --json > "$trial/plan"
test ! -e "$XT_CONFIG"
grep -Fq '"slots":2' "$trial/plan"
grep -Fq '"auto":true' "$trial/plan"
xt connect local --name here --set slots=2 --set placement=automatic --json > "$trial/created"
grep -Fq '"written":true' "$trial/created"
"$HOME/.local/bin/xt" connections --search local --json > "$trial/connected"
grep -Fq '"slots":2' "$trial/connected"
grep -Fq '"auto":true' "$trial/connected"
xt-tray --check > "$trial/menu"
grep -F 'Local queue at login' "$trial/menu"
xt setup xtd --print > "$trial/queue.service"
grep -F "$PWD/bin/xtd" "$trial/queue.service"
xt run -t here --no-source -- 'printf "hello from Linux slot %s\n" "$XT_SLOT"'
xt logs --recent 1 --search 'hello from Linux slot' > "$trial/output"
grep -F 'hello from Linux slot' "$trial/output"
# Keep the token inside the test shell and use loopback in the isolated
# container. Closing the parent pipe stops this private read-only console.
bash -eu <<'CHECK'
coproc UI { exec xt ui --parent-stdin; }
pid=$UI_PID
read -rt 10 link <&"${UI[0]}"
[[ $link =~ ^http://127\.0\.0\.1:([0-9]+)/#([0-9a-f]{64})$ ]]
port=${BASH_REMATCH[1]}
token=${BASH_REMATCH[2]}
read -r id _ < "$HOME/output"
[[ $id =~ ^[0-9]{6}-[0-9]{6}-[0-9a-f]{8}$ ]]
body='{"search":"HELLO FROM LINUX","ignore_case":true}'
exec 3<>"/dev/tcp/127.0.0.1/$port"
{
  printf 'POST /v1/runs/%s/log/search HTTP/1.1\r\nHost: 127.0.0.1:%s\r\n' "$id" "$port"
  printf 'Origin: http://127.0.0.1:%s\r\nAuthorization: Bearer %s\r\n' "$port" "$token"
  printf 'Content-Type: application/json\r\nContent-Length: %s\r\n\r\n%s' "${#body}" "$body"
} >&3
reply=$(cat <&3)
[[ $reply == 'HTTP/1.1 200 '* && $reply == *'"matched":"hello from Linux"'* ]]
printf '\n' >&"${UI[1]}"
wait "$pid"
echo "Read-only dashboard search returned the saved Linux output"
CHECK
# Hold the first two jobs until both slots are occupied. Starting another
# job in either occupied slot would fail its exclusive mkdir.
pids=""
for n in 1 2 3 4; do
  if [ "$n" -le 2 ]; then route=auto; else route=here; fi
  xt run -t "$route" --no-source -- "job=$n"'
    set -eu
    case "$XT_SLOT" in 1|2) ;; *) exit 1 ;; esac
    mkdir "$HOME/active-$XT_SLOT"
    for i in {1..150}; do
      test ! -f "$HOME/release" || break
      sleep 0.1
    done
    test -f "$HOME/release"
    rmdir "$HOME/active-$XT_SLOT"
    echo "finished slot $XT_SLOT job $job"
  ' > "$trial/job-$n" &
  pids="$pids $!"
done
i=0
until test -d "$trial/active-1" && test -d "$trial/active-2"; do
  i=$((i+1))
  test "$i" -lt 120
  sleep 0.1
done
while true; do
  xt ps --all > "$trial/active"
  if test "$(grep -c ' queued ' "$trial/active")" -eq 2; then break; fi
  i=$((i+1))
  test "$i" -lt 120 || { cat "$trial/active"; exit 1; }
  sleep 0.1
done
if xt edit-connection here --set slots=1 --apply 2>"$trial/busy"; then exit 1; fi
grep -Fq 'queued, running or unsettled work' "$trial/busy"
touch "$trial/release"
for pid in $pids; do wait "$pid"; done
test "$(grep -h '^finished slot ' "$trial"/job-* | wc -l)" -eq 4
echo "Four jobs completed across two slots"
xt edit-connection here --set slots=1 --set placement=explicit --apply --json > "$trial/resized"
grep -Fq '"written":true' "$trial/resized"
"$HOME/.local/bin/xt" connections --search local --json > "$trial/connected"
grep -Fq '"slots":1' "$trial/connected"
grep -Fq '"auto":false' "$trial/connected"
echo "Changed placement after the last job released its slot"
cat >> "$XT_CONFIG" <<EOF
[targets.other]
kind='ssh'
host='unused.invalid'
ssh=['/bin/false']
os='linux'
arch='$arch'
work_dir='/tmp/work'
EOF
xt targets > "$trial/targets"
grep -F "arch:$2" "$trial/targets"
helper=libexec/crosstown/xtd-linux-$other
checksum=$(sha256sum "$helper")
xt doctor --ssh --offline --json > "$trial/doctor"
grep -F '"source":"app bundle"' "$trial/doctor"
grep -Fq "${checksum%% *}" "$trial/doctor"
if [ "${XT_TEST_UPDATES:-}" = 1 ]; then
  xt-tray --unlink-xt
  feed="$trial/feed"
  root="$trial/managed desktop"
  mkdir "$feed"
  head -c 32 /dev/urandom > "$trial/seed"
  key=$(xt update public-key < "$trial/seed")
  publish_desktop() {
    xt update publish --desktop --from "$PWD" --into "$feed" --sequence "$1" --release "$2" < "$trial/seed"
  }
  publish_desktop 1 "$1"
  xt update install --desktop --root "$root" --source "$feed" --key "$key" > "$trial/installed"
  stable="$root/current/Crosstown/bin"
  "$stable/xt-tray" --link-xt
  link="$HOME/.local/bin/xt"
  test "$(readlink "$link")" = "$stable/xt"
  "$stable/xt-tray" --check | grep -F 'Running build 1'
  previous=$(readlink "$root/current")
  publish_desktop 2 "$1"
  "$link" update check --root "$root" > "$trial/offer"
  offer=$(sed -n 's/.*"offer_id":"\([0-9a-f]*\)".*/\1/p' "$trial/offer")
  test "${#offer}" = 64
  "$link" update apply --root "$root" --expected "$offer" > "$trial/applied"
  test "$previous" != "$(readlink "$root/current")"
  "$stable/xt-tray" --check | grep -F 'Running build 2'
  for client in "$link" "$root/$previous/Crosstown/bin/xt"; do
    "$client" doctor --ssh --offline --json | grep -Fq '"source":"signed release"'
  done
  "$link" run -t here --no-source -- 'echo updated' | grep -Fx 'updated'
  "$stable/xt-tray" --unlink-xt
  test ! -L "$link"
  xt-tray --link-xt
  echo "Managed update, links and both worker generations verified"
fi
# Damage only the temporary extracted copy, keeping the length the same.
printf X | dd of="$helper" bs=1 seek=0 conv=notrunc 2>/dev/null
if xt doctor --ssh --offline --json > "$trial/damaged"; then exit 1; fi
grep -F 'digest mismatch' "$trial/damaged"
inspect_worker invalid
xt-tray --unlink-xt
test ! -L "$HOME/.local/bin/xt"
echo "Crosstown Linux $2 queue, tray, connections, logs and $other worker checks passed."
