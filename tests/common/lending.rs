use super::{World, fs};

// Real queue client, probes, source transfer, receipt parser and run ledger.
// Stand in only for the remote VM queue and guest, without requiring KVM.
pub fn lending_lab(mode: &str) -> World {
    use std::os::unix::fs::PermissionsExt;
    let w = World::new("");
    let helper = w.root.join("vm-ssh");
    fs::write(&helper,r#"#!/bin/bash
set -eu
line=${!#}
case "$line" in
  *".xtd 1 probe "*)
    # The simulated workers have spare capacity regardless of the test host's load.
    "$REAL_SSH" "$@" | sed -E 's/"free_memory_bytes":[0-9]+/"free_memory_bytes":4294967296/g; s/"load_one":[0-9.]+/"load_one":0.0/g'
    exit ;;
  *".xtd 1 vm-check "*|*".xtd 1 queue "*|*".xtd 1 run-vm "*|*".xtd 1 status "*) ;;
  *) exec "$REAL_SSH" "$@" ;;
esac
# Arguments are fixed test paths and the protocol's plain identifiers.
read -r helper version mode work workspace slot run <<< "$line"
base=${work%/*}
image=$(cat "$work/image")
offer='{"engine":"qemu-kvm","id":"'"$image"'","cpus":1,"memory_mib":512,"disk_bytes":1048576}'
case "$mode" in
  vm-check) echo "$offer" ;;
  queue)
    read -r request
    echo '{"state":"ready","slot":1}'
    cat >/dev/null ;;
  run-vm)
    IFS= read -r -d '' request
    printf '%s' "$request" > "$base/$run.json"
    echo "$run" >> "$base/ran"
    echo "output $run"
    if [ "$(wc -l < "$base/ran")" -eq 1 ]; then
      echo changed > "$base/app/a.txt"
      sleep .1
    fi ;;
  status)
    code=17
    flag=''
    if [ "$(head -1 "$base/ran")" = "$run" ] || [ "$(cat "$base/mode")" = twice ]; then
      code=125
      case "$(cat "$base/mode")" in
        normal) ;;
        malformed) flag=',"preempted":false' ;;
        *) flag=',"preempted":true' ;;
      esac
    fi
    echo "exit $code"
    printf '{"exit":%s,"run":"%s","workspace":"%s","vm_image":%s,"containment":"vm","offline":true,"removed":true,"image":"%s","arch":"x64"%s}\n' "$code" "$run" "$workspace" "$offer" "$image" "$flag" ;;
esac
"#.replace("$REAL_SSH", &format!("{}/tests/fake-ssh",env!("CARGO_MANIFEST_DIR")))).unwrap();
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
    let image = format!("sha256:{}", "a".repeat(64));
    fs::write(w.root.join("mode"), mode).unwrap();
    let mut cfg = String::from("[groups]\nlab=['one','two','three']\n");
    for name in ["one", "two", "three"] {
        let work = w.root.join(name);
        fs::create_dir(&work).unwrap();
        fs::write(work.join("image"), &image).unwrap();
        fs::write(work.join("queue.toml"), "slots=1\nminimum_runtime='vm'\n").unwrap();
        cfg.push_str(&format!(
            r#"
[targets.{name}]
kind='ssh'
host='builder@{name}'
work_dir='{}'
ssh=['{}']
slots=1
runtime='vm'
worker_queue=true
image='{image}'
egress=[]
"#,
            work.display(),
            helper.display()
        ));
    }
    fs::write(&w.config, cfg).unwrap();
    w
}
