#!/bin/sh
# Run inside a disposable, non-root Linux x86-64 container with empty
# tmpfs directories, no network, no host mounts, and a read-only root.
# Feed a trusted tar stream with xt, xtd and xt-tray on stdin.
set -eu
test "$(id -u)" != 0
root=/var/lib/crosstown-worker
unit=/etc/systemd/system/crosstown-worker.service
tools=/usr/local/lib/crosstown
for dir in "$root" "$tools" /etc/systemd/system; do
    grep -q " $dir tmpfs " /proc/mounts
    test -z "$(ls -A "$dir")"
done
work="$root/work"
mkdir "$work"
export HOME="$root" XT_CONFIG="$root/targets.toml" XT_STATE_DIR="$root/state"
unset XT_KEY XT_DIRECT_CALLER
cd "$tools"
tar -xf -
./xt setup xtd --worker --print > "$unit"
./xt-tray --check > "$root/menu"
grep -F 'Check lending status' "$root/menu"
./xt-tray --demo --check > "$root/demo"
if grep -F 'Check lending status' "$root/demo"; then exit 1; fi
cat > "$work/queue.toml" <<'POLICY'
slots = 1
minimum_runtime = "vm"
[trust]
state_dir = "/var/lib/crosstown-worker/state"
target = "studio"
[lend]
idle_for = "10m"
cpu = 2
mem = "4G"
cache_disk = "16G"
runtime = "vm"
yield_after = "60s"
POLICY
control() {
    ./xtd worker "$1" "$work" > "$root/status"
}
assert_has() {
    grep -Fq "$1" "$root/status" || { cat "$root/status"; exit 1; }
}
control status
assert_has '"paused":false'
assert_has '"yield_seconds":60'
control pause-lending
control pause-lending
control status
assert_has '"paused":true'
assert_has '"owner_wait":"lending paused by owner"'
if XT_DIRECT_CALLER=borrower ./xtd worker resume-lending "$work"; then exit 1; fi
if XT_KEY=agent ./xtd worker resume-lending "$work"; then exit 1; fi
control resume
assert_has '"paused":true'
control drain
control resume-lending
control status
assert_has '"paused":false'
assert_has '"drained":true'
control resume
assert_has '"draining":false'
assert_has '"paused":false'
echo 'Linux lending controls passed'
