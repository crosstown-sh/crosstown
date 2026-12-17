use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    process::{Command, Stdio},
};

fn xt(dir: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_xt"));
    cmd.current_dir(dir)
        .args(args)
        .env_remove("XT_KEY")
        .env("HOME", dir)
        .env("XT_CONFIG", "cfg/targets.toml")
        .env("XT_STATE_DIR", dir.join("state"))
        .env("XT_TAILSCALE_FALLBACKS", "");
    cmd
}
fn ok(cmd: &mut Command) -> Value {
    let out = cmd.arg("--json").output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    serde_json::from_slice(&out.stdout).unwrap()
}
fn refused(cmd: &mut Command) {
    let out = cmd.output().unwrap();
    assert!(!out.status.success());
    assert!(!String::from_utf8_lossy(&out.stderr).contains("panicked"));
}
fn config(dir: &Path) -> toml::Table {
    toml::from_str(&fs::read_to_string(dir.join("cfg/targets.toml")).unwrap()).unwrap()
}

#[test]
fn owner_settings_are_reviewed_and_local_only() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    for args in [
        &["add", "home", "--local", "--hours", "08:00-08:00"][..],
        &["add", "home", "--local", "--idle-for", "later"],
        &["add", "box", "--ssh", "host", "--work-dir", "/srv/work", "--hours", "19:00-08:00"],
        &["add", "box", "--ssh", "host", "--work-dir", "/srv/work", "--mains-only"],
        &["add", "box", "--ssh", "host", "--work-dir", "/srv/work", "--idle-for", "10m"],
    ] {
        refused(&mut xt(dir, args));
    }
    let args = ["add", "home", "--local", "--hours", "19:00-08:00", "--idle-for", "10m", "--mains-only"];
    let preview = ok(xt(dir, &args).arg("--dry-run"));
    assert!(!dir.join("cfg/targets.toml").exists());
    let row = &preview["targets"][0];
    assert_eq!(row["hours"], "19:00-08:00");
    assert_eq!(row["idle_for"], "10m");
    assert_eq!(row["on_battery"], false);
    let saved = ok(&mut xt(dir, &args));
    assert_eq!(saved["targets"], preview["targets"]);
    let target = &config(dir)["targets"]["home"];
    assert_eq!(target["hours"].as_str(), Some("19:00-08:00"));
    assert_eq!(target["idle_for"].as_str(), Some("10m"));
    assert_eq!(target["on_battery"].as_bool(), Some(false));
    let edit = ["edit-connection", "home", "--set", "power=any", "--set", "hours=", "--set", "idle_for=", "--apply"];
    let cleared = ok(&mut xt(dir, &edit));
    assert_eq!(cleared["before"]["fields"]["power"], "mains-only");
    assert_eq!(cleared["before"]["fields"]["placement"], "automatic");
    let cfg = config(dir);
    for key in ["hours", "idle_for", "on_battery"] {
        assert!(cfg["targets"]["home"].get(key).is_none());
    }
    let from_library = ok(&mut xt(
        dir,
        &[
            "connect",
            "local",
            "--name",
            "office",
            "--set",
            "hours=19:00-08:00",
            "--set",
            "idle_for=10m",
            "--set",
            "power=mains-only",
            "--dry-run",
        ],
    ));
    for key in ["hours", "idle_for", "on_battery"] {
        assert_eq!(from_library["targets"][0][key], row[key]);
    }
    for invalid in ["hours=09:00-09:00", "idle_for=never", "power=always"] {
        refused(&mut xt(dir, &["connect", "local", "--set", invalid, "--dry-run"]));
    }
    for setting in ["power=mains-only", "idle_for=60s", "hours=09:00-17:00"] {
        refused(&mut xt(dir, &["connect", "local", "--set", setting, "--request"]));
        refused(&mut xt(dir, &["edit-connection", "home", "--set", setting, "--request"]));
    }
}

#[test]
fn initial_setup_can_preview_and_preserves_comments_and_literal_names() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let args = ["add", "local.dev", "--local", "--slots", "3", "--tag", "arch-test", "--tag", "compiler=12.3"];
    let preview = ok(xt(dir, &args).arg("--dry-run"));
    assert_eq!(preview["written"], false);
    assert!(!dir.join("cfg").exists());
    let actual = ok(&mut xt(dir, &args));
    assert_eq!(actual["targets"], preview["targets"]);
    assert_eq!(actual["targets"][0]["auto"], true);
    let file = dir.join("cfg/targets.toml");
    assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
    let before = format!(
        "{}# keep this line\n[groups]\nnightly = ['local.dev'] # no newline",
        fs::read_to_string(&file).unwrap()
    );
    fs::write(&file, &before).unwrap();
    let result = ok(&mut xt(dir, &["add", "mini", "--ssh", "m@worker", "--work-dir", "/srv/builds and tests"]));
    assert_eq!(result["targets"][0]["auto"], false);
    assert!(fs::read_to_string(&file).unwrap().starts_with(&before));
    let cfg = config(dir);
    assert_eq!(cfg["targets"]["local.dev"]["slots"].as_integer(), Some(3));
    assert_eq!(cfg["targets"]["mini"]["host"].as_str(), Some("m@worker"));
    assert!(!dir.join("state").exists());
}

#[test]
fn imports_exact_aliases_as_a_batch_without_running_ssh_directives() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    fs::create_dir(dir.join(".ssh")).unwrap();
    fs::write(
        dir.join(".ssh/config"),
        r#"
        Host *
          ProxyCommand touch executed
        hOsT=west east.dev *.private # comment
          IdentityFile /do/not/copy
        Include somefile
        Host !not-me ambiguous
        Match exec "touch executed"
        Host -oops bad? bad[1] user@host
        Host west
    "#,
    )
    .unwrap();
    assert_eq!(ok(&mut xt(dir, &["import"]))["candidates"], json!({"west":"west","east.dev":"east.dev"}));
    assert!(!dir.join("cfg").exists());
    for second in ["other", "west"] {
        refused(&mut xt(dir, &["import", "west", second, "--work-dir", "/build"]));
    }
    let imported =
        ok(&mut xt(dir, &["import", "west", "east.dev", "--work-dir", "/build", "--tag", "os-team", "--slots", "2"]));
    assert_eq!(imported["targets"].as_array().unwrap().len(), 2);
    assert_eq!(config(dir)["targets"]["east.dev"]["auto"].as_bool(), Some(false));
    assert!(!fs::read_to_string(dir.join("cfg/targets.toml")).unwrap().contains("do/not/copy"));
    assert!(!dir.join("executed").exists());
}

#[test]
fn tailnet_uses_full_dns_names_rejects_collisions_and_never_connects() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let script = dir.join("tailscale");
    fs::write(&script, "#!/bin/sh\n[ \"$*\" = 'status --json' ] || exit 1\n/bin/cat peers\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    let cmd = || {
        let mut c = xt(dir, &["import", "--tailnet", "mini", "--work-dir", "/srv/xt", "--auto"]);
        c.env("PATH", dir);
        c
    };
    fs::write(dir.join("peers"), r#"{"Peer":{"1":{"DNSName":"mini.one."},"2":{"DNSName":"mini.two."}}}"#).unwrap();
    refused(&mut cmd());
    assert!(!dir.join("cfg").exists());
    fs::write(dir.join("peers"), r#"{"Peer":{"1":{"DNSName":"mini.one."},"2":{"DNSName":"mini two."},"3":{}}}"#)
        .unwrap();
    let out = ok(&mut cmd());
    assert_eq!(out["targets"][0]["host"], "mini.one");
    assert_eq!(out["targets"][0]["auto"], true);
    assert!(!dir.join("state").exists());
}

#[test]
fn external_offer_uses_existing_provider_labels_and_validation_without_executing_adapter() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    fs::create_dir(dir.join("cfg")).unwrap();
    fs::write(
        dir.join("cfg/targets.toml"),
        r#"
[providers.studio]
tags = ["pool=west"]
[providers.studio.executor]
account = "demo"
protocol = ["/opt/never-invoked"]
runtime = "container"
"#,
    )
    .unwrap();
    let args = ["add", "batch", "--from", "body.toml", "--tag", "render"];
    fs::write(dir.join("body.toml"), "kind='executor'\nprovider='missing'\n").unwrap();
    refused(&mut xt(dir, &args));
    fs::write(
        dir.join("body.toml"),
        r#"
kind="executor"
provider="studio"
offer={size="full"}
tags=["sdk=16.10"]
included_minutes=100
max_job_minutes=5
[env]
EXAMPLE = "private-input"
"#,
    )
    .unwrap();
    let out = ok(&mut xt(dir, &args));
    assert!(!out.to_string().contains("private-input"));
    let row = &out["targets"][0];
    for tag in ["pool=west", "sdk=16.10", "render"] {
        assert!(row["tags"].as_array().unwrap().contains(&json!(tag)));
    }
    assert_eq!(row["auto"], false);
    assert_eq!(config(dir)["targets"]["batch"]["offer"]["size"].as_str(), Some("full"));
}

#[test]
fn refusals_preserve_the_entire_file_and_agent_keys_cannot_manage_targets() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let file = dir.join("cfg/targets.toml");
    fs::create_dir(dir.join("cfg")).unwrap();
    let before = "[targets.here]\nkind='local'\n[groups]\nall=['here']\n";
    fs::write(&file, before).unwrap();
    fs::write(dir.join("aliases"), "Host new here").unwrap();
    for args in [
        &["add", "here", "--local"][..],
        &["add", "all", "--local"],
        &["add", "new", "--local", "--slots", "0"],
        &["add", "new", "--local", "--tag", "sdk>=12"],
        &["add", "..", "--local"],
        &["add", "new", "--ssh", "bad host", "--work-dir", "/srv"],
        &["add", "new", "--ssh", "host", "--work-dir", "/"],
        &["add", "new", "--ssh", "host", "--work-dir", "../tmp"],
        &["import", "new", "here", "--ssh-config", "aliases", "--work-dir", "/srv/xt"],
    ] {
        refused(&mut xt(dir, args));
        assert_eq!(fs::read_to_string(&file).unwrap(), before);
    }
    for args in [&["add", "new", "--local"][..], &["import", "--ssh-config", "aliases"]] {
        refused(xt(dir, args).env("XT_KEY", "invalid"));
    }
    fs::rename(&file, dir.join("managed")).unwrap();
    symlink(dir.join("managed"), &file).unwrap();
    refused(&mut xt(dir, &["add", "new", "--local"]));
    assert!(file.is_symlink());
    assert_eq!(fs::read_to_string(&file).unwrap(), before);
}

#[test]
fn simultaneous_writers_preserve_every_success_and_accept_a_duplicate_only_once() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let writers: Vec<_> = (0..12)
        .map(|i| {
            xt(dir, &["add", &format!("box{}", i.min(8)), "--ssh", "build", "--work-dir", "/srv/xt"])
                .env("XT_STATE_DIR", dir.join(i.to_string()))
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    let mut success = 0;
    for c in writers {
        let out = c.wait_with_output().unwrap();
        if out.status.success() {
            success += 1
        } else {
            assert!(String::from_utf8_lossy(&out.stderr).contains("already exists"));
        }
    }
    assert_eq!(success, 9);
    assert_eq!(config(dir)["targets"].as_table().unwrap().len(), 9);
}

#[test]
fn cli_can_create_a_named_provider_and_target_atomically() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    fs::write(
        dir.join("offer.toml"),
        "kind='executor'\nprovider='studio'\nmax_job_minutes=5\nincluded_minutes=100\noffer={size='medium'}\n",
    )
    .unwrap();
    fs::write(
        dir.join("vendor.toml"),
        "tags=['pool=east']\n[executor]\naccount='test'\nruntime='container'\nprotocol=['/not-called']\n",
    )
    .unwrap();
    let args = ["add", "ci", "--from", "offer.toml", "--provider-from", "vendor.toml"];
    let preview = ok(xt(dir, &args).arg("--dry-run"));
    assert!(!dir.join("cfg").exists());
    assert_eq!(preview["new_provider"], "studio");
    assert_eq!(preview["targets"][0]["tags"][0], "pool=east");
    let saved = ok(&mut xt(dir, &args));
    assert_eq!(saved["targets"], preview["targets"]);
    assert_eq!(config(dir)["providers"]["studio"]["executor"]["account"].as_str(), Some("test"));
    refused(&mut xt(dir, &["add", "other", "--from", "offer.toml", "--provider-from", "vendor.toml"]));
    assert!(config(dir)["targets"].get("other").is_none());
}

#[test]
fn every_catalogue_entry_has_a_valid_explicit_only_target() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let library = ok(&mut xt(dir, &["connections"]));
    let services = library["services"].as_array().unwrap();
    assert!(services.len() >= 30);
    let mut ids = std::collections::HashSet::new();
    for s in services {
        let id = s["id"].as_str().unwrap();
        assert!(ids.insert(id));
        let mut cmd = xt(dir, &["connect", id, "--dry-run"]);
        let save_dir = tempfile::tempdir().unwrap();
        let save = save_dir.path();
        let mut writer = xt(save, &["connect", id]);
        for spec in s["fields"].as_array().unwrap() {
            if !spec["default"].is_null() || !spec["when"].is_null() || spec["optional"] == true {
                continue;
            }
            let k = spec["key"].as_str().unwrap();
            let v = match k {
                "adapter" => "/opt/bin/xt-adapter",
                "account" => "team-builds",
                "token_env" => "STUDIO_TOKEN",
                "user" => "builder",
                "included_minutes" => "60",
                "max_job_minutes" => "10",
                "runtime" => "container",
                "repo" => "team/ci",
                "runs_on" => "runner-4",
                "project" => "circleci/org/project",
                "definition_id" => "pipeline-1",
                "host" => "builder@box",
                "work_dir" => "/srv/build",
                "platform" => "linux-arm64",
                "socket" => "/var/run/docker.sock",
                "client" => "/usr/local/bin/docker",
                "image" => &format!("sha256:{}", "0".repeat(64)),
                "scheduler_role" => "arn:aws:iam::123456789012:role/crosstown-scheduler",
                "minute_rate" => "1",
                _ => panic!("no fixture for {id} {k}"),
            };
            cmd.arg("--set").arg(format!("{k}={v}"));
            writer.arg("--set").arg(format!("{k}={v}"));
        }
        writer.args(["--set", "tags=render, sdk=16.10"]);
        let pooled = !matches!(s["kind"].as_str(), Some("ssh" | "local"));
        let fields = s["fields"].as_array().unwrap();
        assert!(fields.iter().any(|f| f["key"] == "tags" && f["optional"] == true));
        assert_eq!(fields.iter().any(|f| f["key"] == "provider_tags" && f["optional"] == true), pooled);
        if pooled {
            writer.args(["--set", "provider_tags=region=west"]);
        }
        let created = ok(&mut writer);
        let tags = created["targets"][0]["tags"].as_array().unwrap();
        assert!(tags.contains(&json!("sdk=16.10")));
        assert_eq!(tags.contains(&json!("region=west")), pooled);
        let removal = ok(&mut xt(save, &["disconnect", id, "--apply"]));
        assert_eq!(removal["before"]["service"], id);
        assert_eq!(removal["before"]["fields"]["tags"], "render,sdk=16.10");
        if pooled {
            assert_eq!(removal["before"]["fields"]["provider_tags"], "region=west");
        }
        assert_eq!(removal["written"], true);
        assert_eq!(config(save), toml::Table::new());
        let r = ok(&mut cmd);
        assert_eq!(r["written"], false);
        assert_eq!(r["targets"][0]["kind"], s["kind"]);
        assert_eq!(r["targets"][0]["auto"], false);
        assert_eq!(r["targets"][0]["slots"], 1);
    }
    assert!(!dir.join("cfg").exists());
}

#[test]
fn connection_tags_match_real_runs_and_reject_invalid_or_reserved_claims() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    for field in [
        "tags=cap:ports",
        "tags=trust:owned",
        "tags=arch:arm64",
        "tags=cpu:4",
        "tags=render,,sim",
        "tags=a, a",
        "tags=sdk>=16",
        "tags=bad name",
        "tags=runtime=vm",
        "provider_tags=west",
    ] {
        refused(&mut xt(dir, &["connect", "local", "--set", field]));
    }
    assert!(!dir.join("cfg").exists());
    let setup = ["connect", "local", "--set", "tags=sim:ios, sdk=15, sdk=16.10"];
    let plan = ok(xt(dir, &setup).arg("--dry-run"));
    assert_eq!(plan["targets"], ok(&mut xt(dir, &setup))["targets"]);
    let run = ["run", "-t", "local", "--need", "sim:ios", "--need", "sdk>=16.2", "--", "touch", "matched"];
    let result = xt(dir, &run).output().unwrap();
    assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
    assert!(dir.join("matched").exists());
    ok(&mut xt(dir, &["edit-connection", "local", "--set", "tags=", "--apply"]));
    assert!(config(dir)["targets"]["local"].get("tags").is_none());
    let mut missing = run;
    *missing.last_mut().unwrap() = "unmatched";
    assert_eq!(xt(dir, &missing).output().unwrap().status.code(), Some(125));
    assert!(!dir.join("unmatched").exists());
}

#[test]
fn connection_tags_survive_runner_changes_without_masking_preset_facts() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let setup = ["connect", "tesser", "--set", "repo=team/runs"];
    for claim in ["tags=vcpus=80", "provider_tags=pool=other", "tags=image=other"] {
        refused(xt(dir, &setup).args(["--request", "--set", claim]));
    }
    ok(xt(dir, &setup).args(["--set", "tags=render", "--set", "provider_tags=region=west"]));
    let edit = ok(&mut xt(dir, &["edit-connection", "tesser", "--set", "runs_on=tesser-4vcpu", "--apply"]));
    let tags = edit["runner"]["tags"].as_array().unwrap();
    for tag in ["render", "region=west", "vcpus=4"] {
        assert!(tags.contains(&json!(tag)));
    }
    assert!(!tags.contains(&json!("vcpus=2")));
    assert_eq!(edit["before"]["fields"]["tags"], "render");
    ok(&mut xt(dir, &["edit-connection", "tesser", "--set", "runs_on=custom", "--set", "provider_tags=", "--apply"]));
    let cfg = config(dir);
    assert_eq!(cfg["targets"]["tesser"]["tags"].as_array().unwrap(), &[toml::Value::from("render")]);
    assert!(cfg["providers"]["ci-tesser"].get("tags").is_none());
}

#[test]
fn catalog_saves_only_validated_fields_and_never_overwrites() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let args = ["connect", "tesser", "--name", "runner", "--set", "repo=team/runs", "--set", "auth=keychain"];
    ok(&mut xt(dir, &args));
    let before = config(dir);
    let t = &before["targets"]["runner"];
    assert_eq!(t["catalog"].as_str(), Some("tesser"));
    assert_eq!(t["runs_on"].as_str(), Some("tesser-2vcpu-no-snapshot"));
    assert!(before["providers"]["runner-login"]["login"].is_table());
    assert_eq!(before["providers"]["runner-login"]["included_only"].as_bool(), Some(true));
    assert_eq!(t["included_minutes"].as_integer(), Some(0));
    refused(&mut xt(
        dir,
        &["connect", "github", "--request", "--set", "repo=team/run", "--set", "included_minutes=10"],
    ));
    let results = ok(&mut xt(dir, &["connections", "--search", "TeSsEr"]));
    assert_eq!(results["services"].as_array().unwrap().len(), 1);
    assert_eq!(results["services"][0]["configured"], json!(["runner"]));
    refused(&mut xt(dir, &args));
    for bad in ["token=secret", "auth=custom", "runs_on=$(bad)", "auto=true", "repo=team/double", "token_command=bad"] {
        refused(&mut xt(dir, &["connect", "github", "--set", "repo=team/runs", "--set", bad]));
    }
    refused(&mut xt(
        dir,
        &[
            "connect",
            "aws",
            "--set",
            "host=-oProxyCommand=bad",
            "--set",
            "work_dir=/srv/ci",
            "--set",
            "platform=linux-x64",
        ],
    ));
    refused(&mut xt(dir, &["connect", "local", "--name", "runner", "--request"]));
    assert_eq!(config(dir), before);
}

#[test]
fn discovery_uses_shared_fields_and_rejects_untrusted_inputs() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    fs::create_dir(dir.join(".ssh")).unwrap();
    fs::write(dir.join(".ssh/config"), "Host staging\nHost * !other\n  ProxyCommand touch dangerous\n").unwrap();
    let expected = json!({"version":1,"items":[{"label":"staging","fields":{"host":"staging"}}],"next":null});
    for id in ["ssh", "aws", "oracle-cloud"] {
        assert_eq!(ok(&mut xt(dir, &["discover", id])), expected);
    }
    assert!(!dir.join("dangerous").exists());
    for service in ["github", "tesser", "depot"] {
        refused(&mut xt(dir, &["discover", service, "--auth", "keychain"]));
        refused(&mut xt(dir, &["discover", service, "--auth", "environment", "--page", "0"]));
        let out = xt(dir, &["discover", service, "--auth", "environment"]).env_remove("GITHUB_TOKEN").output().unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("gh auth login"));
        for branch in ["x?ref=test", "a/../b", "-bad", "test#id", "team/.hidden"] {
            refused(&mut xt(
                dir,
                &["connect", service, "--set", "repo=team/build", "--set", &format!("branch={branch}")],
            ));
        }
    }
    assert!(!dir.join("cfg").exists());
    ok(&mut xt(dir, &["connect", "depot", "--set", "repo=team/build", "--set", "branch=workflows/release"]));
    assert_eq!(config(dir)["targets"]["depot"]["branch"].as_str(), Some("workflows/release"));
}

#[test]
fn adapter_offers_round_trip_in_order_without_running_the_provider() {
    for service in ["external", "executor"] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut args = vec![
            "connect",
            service,
            "--set",
            "account=team",
            "--set",
            "token_env=BUILD_TOKEN",
            "--set",
            "included_minutes=50",
            "--set",
            "max_job_minutes=10",
        ];
        if service == "external" {
            args.extend(["--set", "platform=linux-arm64", "--set", "user=builder", "--set", "work_dir=/srv/build"]);
        } else {
            args.extend(["--set", "runtime=container"]);
        }
        let command = || {
            let mut c = xt(dir, &args);
            c.args(["--set", "adapter=/not/installed"]);
            c
        };
        for invalid in [
            "size",
            "size=",
            "size=big|",
            "size=big|region=west",
            "size=big,size=x",
            "size=big,region=west|region=west,size=big",
            "size=a b",
            "size=$(cmd)",
            ".size=big",
            "region=west|region=east|region=west",
        ] {
            let input = format!("offer={invalid}");
            refused(xt(dir, &args).args(["--request", "--set", &input]));
            refused(command().args(["--set", &input]));
        }
        assert!(!dir.join("cfg").exists());
        let input = "offer=size=big, region=west | region=east,size=big|size=big,region=north";
        let order = json!(["region=west,size=big", "region=east,size=big", "region=north,size=big"]);
        let draft = ok(xt(dir, &args).args(["--request", "--set", input]));
        assert_eq!(draft["written"], false);
        let plan = ok(command().args(["--dry-run", "--set", input]));
        assert_eq!(plan["targets"][0]["offers"], order);
        assert!(!dir.join("cfg").exists());
        assert_eq!(ok(command().args(["--set", input]))["targets"], plan["targets"]);
        let cfg = config(dir);
        let t = &cfg["targets"][service];
        assert_eq!(t["offer"]["region"].as_str(), Some("west"));
        assert_eq!(t["fallback_offers"][1]["region"].as_str(), Some("north"));
        assert!(!ok(&mut xt(dir, &["connections"])).to_string().contains("region=north"));
        let path = dir.join("cfg/targets.toml");
        let original = fs::read_to_string(&path).unwrap();
        let header = format!("[[targets.{service}.fallback_offers]]");
        let position = original.rfind(&format!("\n{header}")).unwrap();
        let unrelated = "\n# unrelated worker\n[targets.here]\nkind='local'\n";
        fs::write(&path, format!("{}{unrelated}{}", &original[..position], &original[position..])).unwrap();
        let before = fs::read_to_string(&path).unwrap();
        refused(&mut xt(dir, &["edit-connection", service, "--set", "offer=size=x|size=x", "--apply"]));
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
        let change = ok(&mut xt(dir, &["edit-connection", service, "--set", "offer=region=south", "--apply"]));
        assert_eq!(
            change["before"]["fields"]["offer"],
            "region=west,size=big|region=east,size=big|region=north,size=big"
        );
        assert!(fs::read_to_string(&path).unwrap().contains(unrelated));
        assert!(config(dir)["targets"][service].get("fallback_offers").is_none());
        ok(&mut xt(dir, &["edit-connection", service, "--set", "offer=", "--apply"]));
        assert!(config(dir)["targets"][service].get("offer").is_none());
        ok(&mut xt(dir, &["edit-connection", service, "--set", input, "--apply"]));
        ok(&mut xt(dir, &["disconnect", service, "--apply"]));
        assert_eq!(fs::read_to_string(&path).unwrap(), unrelated);
    }
}

#[test]
fn adapter_oauth_is_reviewed_and_never_set_by_a_request() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let args = [
        "connect",
        "executor",
        "--set",
        "account=builds",
        "--set",
        "token_env=BUILD_TOKEN",
        "--set",
        "included_minutes=60",
        "--set",
        "max_job_minutes=10",
        "--set",
        "runtime=container",
    ];
    for member in
        ["client_id=public", "auth=oauth", "token_url=https://accounts.example.org/token", "scopes=admin", "port=9999"]
    {
        refused(xt(dir, &args).args(["--request", "--set", member]));
    }
    ok(xt(dir, &args).arg("--request"));
    let setup = || {
        let mut c = xt(dir, &args);
        c.args(["--set", "adapter=/no/adapter"]);
        c
    };
    refused(setup().args(["--set", "client_id=unused"]));
    let oauth = || {
        let mut c = setup();
        c.args([
            "--set",
            "auth=oauth",
            "--set",
            "client_id=public",
            "--set",
            "authorize_url=https://accounts.example.org/authorize",
        ]);
        c
    };
    for bad in
        ["http://example.org/token", "https://user@example.org/token", "https://accounts.example.org/token?secret=x"]
    {
        refused(oauth().args(["--set", &format!("token_url={bad}")]));
    }
    let token = "token_url=https://accounts.example.org/token";
    refused(oauth().args(["--set", token, "--set", "port=65536"]));
    refused(oauth().args(["--set", token, "--set", "client_secret=secret"]));
    let preview = ok(oauth().args(["--set", token, "--dry-run"]));
    assert_eq!(preview["targets"][0]["login"]["method"], "oauth");
    assert!(!dir.join("cfg").exists());
    ok(oauth().args(["--set", token, "--set", "scopes=jobs:read jobs:run", "--set", "port=0"]));
    let cfg = config(dir);
    let login = &cfg["providers"]["adapter-executor"]["login"];
    assert_eq!(login["token_env"].as_str(), Some("BUILD_TOKEN"));
    assert_eq!(login["oauth"]["port"].as_integer(), Some(0));
    assert_eq!(login["oauth"]["scopes"][1].as_str(), Some("jobs:run"));
}

#[test]
fn circleci_keychain_is_a_separate_profile() {
    let tmp = tempfile::tempdir().unwrap();
    let result = ok(&mut xt(
        tmp.path(),
        &[
            "connect",
            "circleci",
            "--set",
            "repo=team/ci",
            "--set",
            "project=circleci/org/project",
            "--set",
            "definition_id=pipeline-1",
            "--set",
            "auth=keychain",
        ],
    ));
    let t = &result["targets"][0];
    assert_eq!(t["login"]["method"], "stdin");
    assert_eq!(t["login"]["provider"], "ci-circleci");
    assert_eq!(t["included_only"], true);
}

#[test]
fn edit_and_disconnect_keep_unrelated_bytes_and_allowance_identity() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    fs::create_dir(dir.join("cfg")).unwrap();
    let path = dir.join("cfg/targets.toml");
    let prefix = "# unrelated\r\n[targets.\"spare.host\"]\r\nkind='local' # keep this\r\n";
    fs::write(&path, prefix).unwrap();
    ok(&mut xt(
        dir,
        &[
            "connect",
            "tesser",
            "--name",
            "jobs.one",
            "--set",
            "repo=team/runs",
            "--set",
            "auth=keychain",
            "--set",
            "included_minutes=97",
        ],
    ));
    let before = fs::read(&path).unwrap();
    let edit = ["edit-connection", "jobs.one", "--set", "auth=github-cli", "--set", "branch=release/test"];
    let plan = ok(&mut xt(dir, &edit));
    assert_eq!(plan["before"]["fields"]["auth"], "keychain");
    assert_eq!(plan["after"]["fields"]["included_minutes"], "97");
    assert_eq!(plan["retained_login"], "jobs.one-login");
    assert_eq!(plan["written"], false);
    assert_eq!(fs::read(&path).unwrap(), before);
    for invalid in ["auto=true", "token_command=secret", "included_minutes=-1", "repo=bad", "unknown=test"] {
        refused(&mut xt(dir, &["edit-connection", "jobs.one", "--set", invalid, "--apply"]));
    }
    assert_eq!(fs::read(&path).unwrap(), before);
    let receipt = ok(xt(dir, &edit).arg("--apply"));
    assert_eq!(receipt["written"], true);
    let cfg = config(dir);
    let body = &cfg["targets"]["jobs.one"];
    assert_eq!(body["provider"].as_str(), Some("jobs.one-login"));
    assert_eq!(body["branch"].as_str(), Some("release/test"));
    assert_eq!(body["included_minutes"].as_integer(), Some(97));
    assert_eq!(cfg["providers"]["jobs.one-login"]["included_only"].as_bool(), Some(true));
    assert!(cfg["providers"]["jobs.one-login"].get("login").is_none());
    assert!(fs::read_to_string(&path).unwrap().starts_with(prefix));
    let saved = fs::read(&path).unwrap();
    let disconnect = ["disconnect", "jobs.one"];
    assert_eq!(ok(&mut xt(dir, &disconnect))["written"], false);
    assert_eq!(fs::read(&path).unwrap(), saved);
    ok(xt(dir, &disconnect).arg("--apply"));
    assert_eq!(fs::read_to_string(&path).unwrap(), prefix);
    refused(&mut xt(dir, &["disconnect", "spare.host", "--apply"]));
}

#[test]
fn management_protects_custom_settings_shared_pools_groups_and_the_last_target() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let path = dir.join("cfg/targets.toml");
    ok(&mut xt(dir, &["connect", "github", "--set", "repo=team/runs", "--set", "runs_on=ubuntu-latest"]));
    let original = fs::read_to_string(&path).unwrap();
    for extra in [
        "\n[targets.github.env]\nTOKEN='local-only'\n",
        "\n[groups]\nci=['github']\n",
        "\n[targets.shared]\nkind='github'\nprovider='ci-github'\nrepo='team/other'\nruns_on='linux'\nincluded_minutes=0\n",
    ] {
        let manual = format!("{original}{extra}");
        fs::write(&path, &manual).unwrap();
        ok(&mut xt(dir, &["connections"]));
        let out = xt(dir, &["disconnect", "github", "--apply", "--json"]).output().unwrap();
        assert!(!out.status.success());
        assert!(!String::from_utf8_lossy(&out.stderr).contains("local-only"));
        assert_eq!(fs::read_to_string(&path).unwrap(), manual);
    }
    fs::write(&path, format!("{original}\n[groups]\nci=['github']\n")).unwrap();
    ok(&mut xt(dir, &["edit-connection", "github", "--set", "branch=deploy", "--apply"]));
    assert_eq!(config(dir)["groups"]["ci"][0].as_str(), Some("github"));
    fs::write(&path, &original).unwrap();
    ok(&mut xt(dir, &["disconnect", "github", "--apply"]));
    assert_eq!(fs::read_to_string(&path).unwrap(), "");
    assert_eq!(ok(&mut xt(dir, &["connections"]))["targets"], json!([]));
}

#[test]
fn occupied_slot_and_pending_checks_block_changes_without_interrupting_owners() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let path = dir.join("cfg/targets.toml");
    ok(&mut xt(
        dir,
        &[
            "connect",
            "aws",
            "--name",
            "ci",
            "--set",
            "host=build",
            "--set",
            "work_dir=/srv/build",
            "--set",
            "platform=linux-arm64",
        ],
    ));
    let original = fs::read(&path).unwrap();
    let edit = ["edit-connection", "ci", "--set", "host=other", "--apply"];
    for lock in ["slots/ci/1.lock", "checked-ci.lock", "capacity/ci.lock"] {
        let file = dir.join("state").join(lock);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let guard = fs::File::create(file).unwrap();
        guard.lock().unwrap();
        refused(&mut xt(dir, &edit));
        refused(&mut xt(dir, &["disconnect", "ci", "--apply"]));
        assert_eq!(fs::read(&path).unwrap(), original);
        drop(guard);
    }
    ok(&mut xt(dir, &edit));
    assert_eq!(config(dir)["targets"]["ci"]["host"].as_str(), Some("other"));
    ok(&mut xt(dir, &["add", "here", "--local"]));
    ok(&mut xt(dir, &["overflow", "-t", "ci", "--apply"]));
    let update = ["edit-connection", "ci", "--set", "host=third"];
    assert_eq!(ok(&mut xt(dir, &update))["receives_overflow"], true);
    refused(&mut xt(dir, &["disconnect", "ci", "--apply"]));
    ok(&mut xt(dir, &["overflow", "--off", "--apply"]));
    assert!(ok(&mut xt(dir, &update)).get("receives_overflow").is_none());
    ok(&mut xt(dir, &["disconnect", "ci", "--apply"]));
}

#[test]
fn runner_profiles_apply_known_capabilities_and_clear_them_for_custom_labels() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let services = ok(&mut xt(dir, &["connections"]));
    let mut tested = 0;
    for service in services["services"].as_array().unwrap() {
        let Some(profiles) = service["fields"].as_array().unwrap().iter().find_map(|f| f["profiles"].as_array()) else {
            continue;
        };
        let id = service["id"].as_str().unwrap();
        let mut labels = std::collections::HashSet::new();
        for profile in profiles {
            let label = profile["label"].as_str().unwrap();
            assert!(labels.insert(label));
            let receipt = ok(&mut xt(
                dir,
                &["connect", id, "--set", "repo=org/project", "--set", &format!("runs_on={label}"), "--dry-run"],
            ));
            let target = &receipt["targets"][0];
            assert_eq!(target["github"]["runner"], label);
            let tags = target["tags"].as_array().unwrap();
            // An architecture the provider doesn't document is left for the job to state.
            match profile["arch"].as_str() {
                Some(arch) => assert!(tags.contains(&json!(format!("arch:{arch}")))),
                None => assert!(!tags.iter().any(|t| t.as_str().unwrap().starts_with("arch:"))),
            }
            assert!(tags.contains(&json!(format!("pool={id}"))));
            assert_eq!(
                target["github"]["minute_rate"].as_f64().unwrap(),
                profile["minute_rate"].as_f64().unwrap_or(1.0)
            );
            tested += 1;
        }
    }
    assert!(tested >= 29);
    ok(&mut xt(dir, &["connect", "depot", "--set", "repo=org/project", "--set", "runs_on=depot-ubuntu-24.04-arm-8"]));
    let change = ok(&mut xt(dir, &["edit-connection", "depot", "--set", "runs_on=depot-ubuntu-24.04-4", "--apply"]));
    assert_eq!(change["runner"]["previous_rate"], 4.0);
    assert_eq!(change["runner"]["minute_rate"], 2.0);
    let cfg = config(dir);
    assert_eq!(cfg["targets"]["depot"]["arch"].as_str(), Some("x64"));
    ok(&mut xt(dir, &["edit-connection", "depot", "--set", "runs_on=custom-linux", "--apply"]));
    let cfg = config(dir);
    let t = &cfg["targets"]["depot"];
    for key in ["arch", "tags", "minute_rate"] {
        assert!(t.get(key).is_none());
    }
    assert_eq!(t["included_minutes"].as_integer(), Some(0));
}

#[test]
fn project_app_settings_are_member_only_and_switch_without_replacing_the_pool() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let setup = ["connect", "tesser", "--set", "repo=org/project", "--set", "auth=github-app"];
    ok(xt(dir, &setup).arg("--request"));
    refused(&mut xt(dir, &setup));
    for arg in ["client_id=Iv1.example", "installation_id=42", "minute_rate=2"] {
        refused(xt(dir, &setup).args(["--request", "--set", arg]));
    }
    for arg in [
        "installation_id=0",
        "installation_id=-2",
        "key_command=unsafe",
        "minute_rate=0",
        "minute_rate=inf",
        "minute_rate=NaN",
        "minute_rate=-1",
    ] {
        refused(xt(dir, &setup).args(["--set", "client_id=Iv1.example", "--set", arg]));
    }
    let receipt = ok(xt(dir, &setup).args([
        "--set",
        "client_id=Iv1.example",
        "--set",
        "installation_id=42",
        "--set",
        "minute_rate=1.5",
    ]));
    let gh = &receipt["targets"][0]["github"];
    assert_eq!(gh["installation_id"], "42");
    assert_eq!(gh["minute_rate"], 1.5);
    assert_eq!(config(dir)["providers"]["ci-tesser"]["github_app"]["client_id"].as_str(), Some("Iv1.example"));
    refused(&mut xt(dir, &["edit-connection", "tesser", "--request", "--set", "client_id=other"]));
    ok(&mut xt(dir, &["edit-connection", "tesser", "--set", "auth=keychain", "--apply"]));
    let cfg = config(dir);
    assert!(cfg["providers"]["ci-tesser"].get("github_app").is_none());
    assert!(cfg["providers"]["ci-tesser"]["login"].is_table());
    assert_eq!(cfg["targets"]["tesser"]["minute_rate"].as_float(), Some(1.5));
}

#[test]
fn provider_inventory_uses_only_reviewed_commands_and_binds_the_host_to_the_current_instance() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let address = "203.0.113.17";
    let profiles = [
        (
            "aws",
            "aws",
            "ec2 describe-instances --filters Name=instance-state-name,Values=running --output json",
            "i-123",
            json!({"Reservations":[{"Instances":[
                {"InstanceId":"i-123","State":{"Name":"running"},"Tags":[{"Key":"Other","Value":"sensitive"},{"Key":"Name","Value":"studio"}],"PublicIpAddress":address},
                {"InstanceId":"i-other","State":{"Name":"stopped"},"PublicIpAddress":"203.0.113.15"}]},
                {"Instances":[{"InstanceId":"i-new","State":{"Name":"running"},"PrivateIpAddress":"10.0.0.1"}]}]}),
        ),
        (
            "digitalocean",
            "doctl",
            "compute droplet list --output json",
            "301",
            json!([{"id":301,"name":"studio","status":"active","networks":{"v4":[{"type":"private","ip_address":"203.0.113.12"},{"type":"public","ip_address":address}]},"tags":["sensitive"]},
                    {"id":302,"name":"hidden","status":"off","networks":{"v4":[{"type":"public","ip_address":"203.0.113.99"}]}}]),
        ),
        (
            "hetzner",
            "hcloud",
            "server list --output json",
            "501",
            json!([{"id":501,"name":"studio","status":"running","public_net":{"ipv4":{"ip":address}},"labels":{"team":"sensitive"}},
                {"id":502,"name":"hidden","status":"running","public_net":{"ipv4":{"ip":"169.254.169.254"}}}]),
        ),
        (
            "google-cloud",
            "gcloud",
            "compute instances list --filter=status=RUNNING --format=json --quiet",
            "7001",
            json!([{"id":"7001","name":"studio","status":"RUNNING","networkInterfaces":[{"networkIP":"10.0.0.1"},{"accessConfigs":[{"natIP":address}]}],"metadata":{"secret":"sensitive"}},
             {"id":"7002","status":"TERMINATED","networkInterfaces":[{"accessConfigs":[{"natIP":"203.0.113.66"}]}]}]),
        ),
        (
            "azure",
            "az",
            "vm list --show-details --output json --only-show-errors",
            "vm-389",
            json!([{"vmId":"vm-389","id":"sensitive","name":"studio","powerState":"VM running","publicIps":format!("2001:db8::1,{address}")},
             {"vmId":"vm-42","powerState":"VM deallocated","publicIps":"203.0.113.1"}]),
        ),
        (
            "lightsail",
            "aws",
            "lightsail get-instances --output json",
            "vm-34",
            json!({"instances":[{"name":"studio","arn":"arn:aws:lightsail:zone:sensitive:Instance/vm-34","state":{"name":"running"},"publicIpAddress":address},
             {"arn":"arn:aws:lightsail:zone:sensitive:Instance/other","state":{"name":"stopped"},"publicIpAddress":"203.0.113.69"}]}),
        ),
        (
            "linode",
            "linode-cli",
            "linodes list --json --all-rows",
            "122",
            json!([{"id":122,"label":"studio","status":"running","ipv4":["192.168.1.3",address],"tags":["sensitive"]},
                {"id":123,"status":"offline","ipv4":["203.0.113.65"]}]),
        ),
        (
            "vultr",
            "vultr-cli",
            "instance list --per-page 500 --output json",
            "id-3",
            json!({"instances":[
                {"id":"id-3","label":"studio","status":"active","power_status":"running","main_ip":address,"tags":["sensitive"]},
                {"id":"id-4","status":"active","power_status":"stopped","main_ip":"203.0.113.66"},
                {"id":"id-5","status":"pending","power_status":"running","main_ip":"203.0.113.68"}
            ],"meta":{"total":3}}),
        ),
        (
            "scaleway",
            "scw",
            "instance server list -o json",
            "vm-1",
            json!([{"id":"vm-1","name":"studio","state":"running","public_ips":[{"address":"2001:db8::1"},{"address":address}],"tags":["sensitive"]},
                {"id":"vm-2","state":"stopped","public_ips":[{"address":"203.0.113.18"}]}]),
        ),
    ];
    fs::write(dir.join("ssh"), "#!/bin/sh\necho \"$*\" >> \"$HOME/ssh-log\"\necho 'Linux aarch64'\n").unwrap();
    fs::set_permissions(dir.join("ssh"), fs::Permissions::from_mode(0o700)).unwrap();
    for (service, program, arguments, id, data) in profiles {
        let script = dir.join(program);
        fs::write(
            &script,
            r#"#!/bin/sh
test -z "$XT_CONFIG$XT_STATE_DIR$XT_KEY" || exit 2
echo "$*" >> "$HOME/calls"
echo sensitive-error >&2
printf '%s\n' "$FIXTURE"
exit "$RC"
"#,
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
        let fixture = |args: &[&str]| {
            let mut cmd = xt(dir, args);
            cmd.env("PATH", dir).env("FIXTURE", data.to_string()).env("RC", "0");
            cmd
        };
        let history = |name: &str| fs::read_to_string(dir.join(name)).unwrap_or_default();
        let calls = history("calls");
        let ssh = history("ssh-log");
        let discover = ["discover", service, "--source", "provider"];
        let library = ok(&mut fixture(&["connections", "--search", service]));
        let spec = &library["services"][0]["fields"][0]["discover"]["provider"];
        assert_eq!(spec["command"], format!("{program} {arguments}"));
        assert_eq!(ok(&mut fixture(&["discover", service]))["items"], json!([]));
        refused(fixture(&discover).env("XT_KEY", "invalid"));
        refused(fixture(&discover).args(["--auth", "environment"]));
        refused(fixture(&discover).args(["--page", "2"]));
        refused(fixture(&discover).args(["--inspect", address]));
        refused(fixture(&discover).args(["--instance", id]));
        assert_eq!(history("calls"), calls);
        let result = ok(&mut fixture(&discover));
        assert_eq!(
            result,
            json!({"version":1,"items":[{"label":format!("studio · {id} · {address}"),"instance":id,"fields":{"host":address}}],"next":null})
        );
        assert_eq!(history("calls"), format!("{calls}{arguments}\n"));
        for (host, instance) in [(address, "replaced"), ("203.0.113.18", id), ("-V", id), ("bad user@203.0.113.17", id)]
        {
            refused(fixture(&discover).args(["--inspect", host, "--instance", instance]));
        }
        for (body, status) in [("sensitive-parse", "0"), ("[]", "1")] {
            let out = fixture(&discover).env("FIXTURE", body).env("RC", status).output().unwrap();
            assert!(!out.status.success());
            assert!(!String::from_utf8_lossy(&out.stderr).contains("sensitive"));
            assert!(out.stdout.is_empty());
        }
        assert_eq!(history("ssh-log"), ssh);
        let dest = format!("builder@{address}");
        let inspected = ok(fixture(&discover).args(["--inspect", &dest, "--instance", id]));
        assert_eq!(inspected["items"][0]["instance"], id);
        assert_eq!(inspected["items"][0]["fields"], json!({"platform":"linux-arm64","host":dest}));
        assert!(history("ssh-log").ends_with(&format!("-- {dest} uname -sm\n")));
        assert!(!dir.join("cfg").exists());
    }
    refused(&mut xt(dir, &["discover", "ssh", "--source", "provider"]));
    refused(&mut xt(dir, &["discover", "github", "--source", "provider"]));
}

#[test]
fn provider_inventory_filters_endpoints_and_refuses_conflicting_owners() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let script = dir.join("az");
    fs::write(&script, "#!/bin/sh\nprintf '%s\\n' \"$INVENTORY\"\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    let run = |data: Value| {
        let mut c = xt(dir, &["discover", "azure", "--source", "provider"]);
        c.env("PATH", dir).env("INVENTORY", data.to_string());
        c
    };
    let valid =
        json!({"vmId":"vm1","name":"bad\nname","powerState":"VM running","publicIps":"203.0.113.12,203.0.113.11"});
    let excluded = json!({"vmId":"vm2","name":"hidden","powerState":"VM running","publicIps":"127.0.0.1,169.254.169.254,0.0.0.0,100.64.0.1,10.1.2.3,172.31.255.254,192.168.1.1,224.0.0.1,::1,host.name,-V"});
    let results = ok(&mut run(json!([valid, excluded])));
    assert_eq!(
        results["items"],
        json!([
        {"label":"vm1 · 203.0.113.11","instance":"vm1","fields":{"host":"203.0.113.11"}},
        {"label":"vm1 · 203.0.113.12","instance":"vm1","fields":{"host":"203.0.113.12"}}])
    );
    let other = json!({"vmId":"vm2","powerState":"VM running","publicIps":"203.0.113.12"});
    refused(&mut run(json!([valid, other])));
    refused(&mut run(json!({"vms":[valid]})));
    refused(&mut xt(dir, &["import", "--ssh-config", "missing"]));
}

#[test]
fn only_a_listed_host_gets_an_explicit_platform_lookup() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    fs::create_dir(d.join(".ssh")).unwrap();
    fs::write(d.join(".ssh/config"), "Host builder\nHost * !skip\n").unwrap();
    fs::write(
        d.join("ssh"),
        r#"#!/bin/sh
printf '%s\n' "$@" >> "$HOME/calls"
echo 'sensitive-host-output' >&2
echo "$UNAME"
exit "$RESULT"
"#,
    )
    .unwrap();
    fs::write(d.join("tailscale"),r#"#!/bin/sh
test "$*" = "status --json" || exit 1
echo '{"Peer":{"one":{"DNSName":"build.example.ts.net.","Authorized":true,"UserID":345},"two":{"DNSName":"skip/this."}}}'
"#).unwrap();
    for exe in ["ssh", "tailscale"] {
        fs::set_permissions(d.join(exe), fs::Permissions::from_mode(0o700)).unwrap();
    }
    let fixture = |args: &[&str]| {
        let mut cmd = xt(d, args);
        cmd.env("PATH", d).env("RESULT", "0").env("UNAME", "Linux aarch64");
        cmd
    };
    let listed = ok(&mut fixture(&["discover", "tailscale"]));
    assert_eq!(
        listed,
        json!({"version":1,"items":[{"label":"build","fields":{"host":"build.example.ts.net"}}],"next":null})
    );
    ok(&mut fixture(&["discover", "ssh"]));
    let args = ["discover", "aws", "--inspect", "builder"];
    let calls = d.join("calls");
    for name in ["builderx", "bob@builder", "-V", "builder;ls", "build.example.ts.net", "skip", "box\n"] {
        refused(&mut fixture(&["discover", "ssh", "--inspect", name]));
    }
    refused(&mut fixture(&["discover", "tailscale", "--inspect", "build"]));
    refused(&mut fixture(&["discover", "github", "--auth", "environment", "--inspect", "builder"]));
    refused(fixture(&args).env("XT_KEY", "test"));
    refused(fixture(&args).args(["--page", "2"]));
    refused(&mut fixture(&["connect", "ssh", "--request", "--set", "host=-option", "--set", "work_dir=/srv/build"]));
    let proposal =
        ok(&mut fixture(&["connect", "ssh", "--request", "--set", "host=builder", "--set", "work_dir=/srv/build"]));
    assert_eq!(proposal["status"], "pending_review");
    assert!(!calls.exists());
    let result = ok(&mut fixture(&args));
    assert_eq!(result["items"][0]["fields"], json!({"host":"builder","platform":"linux-arm64"}));
    assert!(!result.to_string().contains("sensitive"));
    let invoked = fs::read_to_string(&calls).unwrap();
    for opt in [
        "StrictHostKeyChecking=yes",
        "ControlPath=none",
        "ForwardAgent=no",
        "ClearAllForwardings=yes",
        "UpdateHostKeys=no",
        "PermitLocalCommand=no",
        "BatchMode=yes",
    ] {
        assert!(invoked.lines().any(|s| s == opt));
    }
    assert!(invoked.ends_with("--\nbuilder\nuname -sm\n"));
    let other =
        ok(fixture(&["discover", "tailscale", "--inspect", "build.example.ts.net"]).env("UNAME", "Darwin x86_64"));
    assert_eq!(other["items"][0]["fields"]["platform"], "macos-x64");
    assert!(fs::read_to_string(&calls).unwrap().ends_with("--\nbuild.example.ts.net\nuname -sm\n"));
    for answer in ["Linux armv7", "Linux aarch64\nhidden", "sensitive-host-output", "FreeBSD x86_64"] {
        let res = fixture(&args).env("UNAME", answer).output().unwrap();
        assert!(!res.status.success());
        assert!(!String::from_utf8_lossy(&res.stderr).contains("sensitive"));
    }
    refused(fixture(&args).env("RESULT", "255"));
    let native = if cfg!(target_os = "macos") { "Darwin" } else { "Linux" };
    let native = format!("{native} {}", std::env::consts::ARCH);
    let here = ok(fixture(&args).env("UNAME", &native));
    assert_eq!(here["items"][0]["worker"], "available");
    assert!(!d.join("cfg").exists());
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires /usr/bin/ssh and a loopback port"]
async fn platform_lookup_uses_openssh_and_rejects_a_changed_host_key() -> anyhow::Result<()> {
    use russh::{
        Channel, ChannelId,
        keys::{PrivateKey, ssh_key::private::Ed25519Keypair},
        server::{self, ChannelOpenHandle, Msg, Session},
    };
    use std::{
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };
    struct Host(Arc<AtomicUsize>);
    impl server::Handler for Host {
        type Error = anyhow::Error;
        async fn auth_none(&mut self, user: &str) -> anyhow::Result<server::Auth> {
            anyhow::ensure!(user == "fixture");
            Ok(server::Auth::Accept)
        }
        async fn channel_open_session(
            &mut self,
            _: Channel<Msg>,
            reply: ChannelOpenHandle,
            _: &mut Session,
        ) -> anyhow::Result<()> {
            reply.accept().await;
            Ok(())
        }
        async fn exec_request(&mut self, id: ChannelId, data: &[u8], session: &mut Session) -> anyhow::Result<()> {
            anyhow::ensure!(data == b"uname -sm");
            self.0.fetch_add(1, Ordering::SeqCst);
            session.channel_success(id)?;
            session.data(id, b"Linux aarch64\n".as_slice())?;
            session.exit_status_request(id, 0)?;
            session.eof(id)?;
            session.close(id)?;
            Ok(())
        }
    }
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path().canonicalize()?;
    let key = |n| -> PrivateKey { Ed25519Keypair::from_seed(&[n; 32]).into() };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let host_entry = format!("[127.0.0.1]:{port} {}\n", key(1).public_key().to_openssh()?);
    fs::write(dir.join("known_hosts"), &host_entry)?;
    fs::create_dir(dir.join(".ssh"))?;
    fs::write(
        dir.join(".ssh/config"),
        format!(
            r#"Host trial
    HostName 127.0.0.1
    User fixture
    Port {port}
    UserKnownHostsFile "{}/known_hosts"
    GlobalKnownHostsFile /dev/null
    IdentityFile none
    IdentityAgent none
    PermitLocalCommand yes
    LocalCommand touch should-never-exist
"#,
            dir.display()
        ),
    )?;
    // OpenSSH reads the login user's home independently of HOME.
    fs::write(dir.join("ssh"), "#!/bin/sh\nexec /usr/bin/ssh -F \"$HOME/.ssh/config\" \"$@\"\n")?;
    fs::set_permissions(dir.join("ssh"), fs::Permissions::from_mode(0o700))?;
    let requests = Arc::new(AtomicUsize::new(0));
    for n in [1, 2] {
        let config = Arc::new(server::Config { keys: vec![key(n)], ..Default::default() });
        let mut cmd = xt(&dir, &["discover", "ssh", "--inspect", "trial", "--json"]);
        cmd.env("PATH", format!("{}:/usr/bin:/bin", dir.display())).env_remove("SSH_AUTH_SOCK");
        let client = tokio::task::spawn_blocking(move || cmd.output());
        let (stream, _) = tokio::time::timeout(Duration::from_secs(12), listener.accept()).await??;
        let session = server::run_stream(config, stream, Host(requests.clone())).await?;
        let out = client.await??;
        if n == 1 {
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            let reply: Value = serde_json::from_slice(&out.stdout)?;
            assert_eq!(reply["items"][0]["fields"]["platform"], "linux-arm64");
        } else {
            assert!(!out.status.success());
            assert!(!String::from_utf8_lossy(&out.stderr).contains("127.0.0.1"));
        }
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        assert_eq!(fs::read_to_string(dir.join("known_hosts"))?, host_entry);
        assert!(!dir.join("should-never-exist").exists());
        assert!(!dir.join("cfg").exists());
        drop(session);
    }
    Ok(())
}

#[test]
fn overflow_only_selects_owned_workers_and_keeps_unrelated_configuration() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let path = dir.join("cfg/targets.toml");
    fs::create_dir(dir.join("cfg")).unwrap();
    let original = r#"# keep this header
[targets.here]
kind="local"
[targets.east]
kind="ssh"
host="east.internal"
auto=false
work_dir="/srv/build"
tags=["pool=east"]
[targets.east.env]
VISIBLE="never-echo-env-value"
[targets.west]
kind="ssh"
host="west.internal"
work_dir="/srv/test"
tree="committed"
[intercept]
move = false #keep me
save_output = true
[intercept.needs]
test=["pool=east"]
"#;
    fs::write(&path, original).unwrap();
    let show = ok(&mut xt(dir, &["overflow"]));
    assert_eq!(show["overflow"]["enabled"], false);
    assert_eq!(show["overflow"]["workers"][1]["committed"], true);
    assert!(!show.to_string().contains("never-echo-env-value"));
    let preview = ok(&mut xt(dir, &["overflow", "--target", "east", "--after", "2m"]));
    assert_eq!(preview["movement"], json!(["east"]));
    assert_eq!(preview["written"], false);
    for args in [
        &["overflow", "--apply"][..],
        &["overflow", "--off", "--target", "east", "--apply"],
        &["overflow", "--target", "east", "--target", "east", "--apply"],
        &["overflow", "--target", "west", "--after", "soon", "--apply"],
        &["overflow", "--off", "--after", "5s", "--apply"],
        &["overflow", "--target", "missing", "--apply"],
        &["overflow", "--target", "here", "--apply"],
    ] {
        refused(&mut xt(dir, args));
    }
    refused(xt(dir, &["overflow", "--target", "east", "--apply"]).env("XT_KEY", "invalid"));
    assert_eq!(fs::read_to_string(&path).unwrap(), original);
    let saved = ok(&mut xt(dir, &["overflow", "--target", "west", "-t", "east", "--after", "2m", "--apply"]));
    assert_eq!(saved["written"], true);
    assert_eq!(saved["movement"], json!(["east", "west"]));
    let tests = saved["routes"].as_array().unwrap().iter().find(|r| r["class"] == "test").unwrap();
    assert_eq!(tests["targets"], json!(["east"]));
    let text = fs::read_to_string(&path).unwrap();
    assert!(
        text.starts_with("# keep this header")
            && text.contains("true #keep me")
            && text.contains("never-echo-env-value")
    );
    let off = ok(&mut xt(dir, &["overflow", "--off", "--apply"]));
    assert_eq!(off["movement"], json!([]));
    assert_eq!(off["overflow"]["after"], "2m");
    assert_eq!(config(dir)["intercept"]["save_output"].as_bool(), Some(true));
    assert!(config(dir)["intercept"]["targets"].as_array().unwrap().is_empty());
    assert!(!dir.join("state/shims").exists());
}

#[test]
fn rental_review_preserves_member_settings_and_protects_the_supervisor() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let create = || {
        xt(
            dir,
            &[
                "connect",
                "external",
                "--name",
                "rental",
                "--set",
                "account=team",
                "--set",
                "token_env=BUILD_TOKEN",
                "--set",
                "included_minutes=30",
                "--set",
                "max_job_minutes=10",
                "--set",
                "platform=linux-arm64",
                "--set",
                "user=builder",
                "--set",
                "work_dir=/srv/xt",
            ],
        )
    };
    let member = [
        "adapter=/not/installed",
        "host_keys=provider",
        "watchdog=required",
        "watchdog_xtd=/opt/crosstown/xtd",
        "watchdog_socket=/var/lib/xt-watch/beat",
        "lease_ttl=30s",
        "uptime_max=12m",
        "warm=one-slot",
        "warm_hours=22:00-06:00",
        "minute_rate=2",
        "minimum_minutes=15",
    ];
    for entry in member {
        refused(create().args(["--request", "--set", entry]));
    }
    let setup = || {
        let mut cmd = create();
        for entry in member {
            cmd.args(["--set", entry]);
        }
        cmd
    };
    refused(create().args(["--set", member[0], "--set", "watchdog=required", "--set", member[3]]));
    let preview = ok(setup().arg("--dry-run"));
    assert!(!dir.join("cfg/targets.toml").exists());
    let receipt = ok(&mut setup());
    assert_eq!(receipt["targets"], preview["targets"]);
    let limits = &receipt["targets"][0]["adapter_limits"];
    assert_eq!(limits["maximum_reservation"], 30.0);
    assert_eq!(
        limits["machine"],
        json!({"pinned_ssh":true,"watchdog":true,"lease_ttl":"30s",
        "uptime_max":"12m","warm":1,"warm_hours":"22:00-06:00"})
    );
    let edit = |change: &str| xt(dir, &["edit-connection", "rental", "--set", change]);
    let original = config(dir);
    for bad in [
        "minute_rate=2.1",
        "minimum_minutes=16",
        "included_minutes=29",
        "minimum_minutes=-1",
        "minute_rate=NaN",
        "minute_rate=0",
        "lease_ttl=5s",
        "lease_ttl=601s",
        "uptime_max=9m",
        "watchdog_xtd=../xtd",
        "watchdog_socket=/opt/crosstown/xtd",
        "warm_hours=11:00-11:01",
    ] {
        refused(edit(bad).arg("--apply"));
    }
    refused(edit("warm=off").arg("--request"));
    let guard = fs::File::create(dir.join("state/warm-rental.lock")).unwrap();
    guard.lock().unwrap();
    refused(edit("warm=off").arg("--apply"));
    refused(&mut xt(dir, &["disconnect", "rental", "--apply"]));
    assert_eq!(config(dir), original);
    drop(guard);
    let changed = ok(edit("user=other").arg("--apply"));
    assert_eq!(&changed["adapter_limits"], limits);
    assert_eq!(config(dir)["providers"], original["providers"]);
    let cleared = ok(edit("watchdog=off").args(["--set", "host_keys=known-hosts", "--set", "warm=off", "--apply"]));
    let cfg = config(dir);
    let machine = &cfg["providers"]["adapter-rental"]["machine"];
    assert!(machine.get("watchdog").is_none() && machine.get("pinned_ssh").is_none());
    for key in ["lease_ttl", "uptime_max", "warm", "warm_hours"] {
        assert!(cfg["targets"]["rental"].get(key).is_none());
    }
    assert_eq!(cleared["adapter_limits"]["machine"]["warm"], 0);
    assert_eq!(ok(&mut edit("minute_rate=0.5"))["adapter_limits"]["maximum_reservation"], 7.5);
}

#[test]
fn capacity_and_automatic_placement_review_all_slots_and_overflow() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let path = dir.join("cfg/targets.toml");
    fs::create_dir(dir.join("cfg")).unwrap();
    fs::write(&path, "[targets.here]\nkind='local'\n[intercept]\nmove=true\n").unwrap();
    let setup =
        ["connect", "ssh", "--set", "host=builder", "--set", "work_dir=/srv/xt", "--set", "platform=linux-arm64"];
    for bad in ["slots=0", "slots=1.5", "slots=65537", "slots=-1", "placement=unknown"] {
        refused(xt(dir, &setup).args(["--set", bad]));
    }
    refused(xt(dir, &setup).args(["--set", "placement=automatic", "--request"]));
    let mut cmd = xt(dir, &setup);
    let created = ok(cmd.args(["--set", "slots=3", "--set", "placement=automatic"]));
    let target = &created["targets"][0];
    assert_eq!(target["slots"], 3);
    assert_eq!(target["auto"], true);
    assert_eq!(target["receives_overflow"], true);
    let original = fs::read(&path).unwrap();
    let adjust = ["edit-connection", "ssh", "--set", "slots=1", "--set", "placement=explicit"];
    let preview = ok(&mut xt(dir, &adjust));
    assert_eq!(preview["before"]["fields"]["slots"], "3");
    assert_eq!(preview["after"]["fields"]["placement"], "explicit");
    assert!(preview.get("receives_overflow").is_none());
    let slot = dir.join("state/slots/ssh/3.lock");
    fs::create_dir_all(slot.parent().unwrap()).unwrap();
    let held = fs::File::create(slot).unwrap();
    held.lock().unwrap();
    refused(xt(dir, &adjust).arg("--apply"));
    refused(&mut xt(dir, &["disconnect", "ssh", "--apply"]));
    assert_eq!(fs::read(&path).unwrap(), original);
    drop(held);
    ok(xt(dir, &adjust).arg("--apply"));
    let cfg = config(dir);
    assert_eq!(cfg["targets"]["ssh"]["auto"].as_bool(), Some(false));
    assert_eq!(cfg["targets"]["ssh"]["slots"].as_integer(), Some(1));
    let again = ok(&mut xt(dir, &["edit-connection", "ssh", "--set", "placement=automatic"]));
    assert_eq!(again["receives_overflow"], true);
}

#[test]
fn existing_dashboard_connections_keep_their_effective_capacity_on_edit() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let path = dir.join("cfg/targets.toml");
    let new = ok(&mut xt(dir, &["connect", "tesser", "--set", "repo=team/runs"]));
    assert_eq!(new["targets"][0]["slots"], 1);
    let raw = fs::read_to_string(&path).unwrap();
    assert!(raw.contains("slots = 1\n"));
    fs::write(&path, raw.replace("slots = 1\n", "")).unwrap();
    let target = &ok(&mut xt(dir, &["connections"]))["targets"][0];
    assert_eq!(target["slots"], 4);
    assert_eq!(target["auto"], false);
    let plan = ok(&mut xt(dir, &["edit-connection", "tesser", "--set", "branch=release", "--apply"]));
    assert_eq!(plan["before"]["fields"]["slots"], "4");
    assert_eq!(plan["after"]["fields"]["slots"], "4");
    assert_eq!(config(dir)["targets"]["tesser"]["slots"].as_integer(), Some(4));
}

#[test]
fn reused_connections_keep_one_pool_across_edits_and_removing_the_original() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let path = dir.join("cfg/targets.toml");
    ok(&mut xt(
        dir,
        &[
            "connect",
            "tesser",
            "--name",
            "ci",
            "--set",
            "repo=team/one",
            "--set",
            "auth=keychain",
            "--set",
            "included_minutes=75",
            "--set",
            "placement=automatic",
            "--set",
            "slots=4",
            "--set",
            "provider_tags=region=west",
        ],
    ));
    let before = fs::read_to_string(&path).unwrap() + "\n# keep this\n";
    fs::write(&path, &before).unwrap();
    let args = [
        "reuse-connection",
        "ci",
        "batch",
        "--set",
        "repo=team/two",
        "--set",
        "runs_on=tesser-4vcpu-no-snapshot",
        "--set",
        "minute_rate=2",
    ];
    let plan = ok(&mut xt(dir, &args));
    assert_eq!(plan["target"], "batch");
    assert_eq!(plan["shared_with"], json!(["ci"]));
    assert_eq!(plan["written"], false);
    assert_eq!(plan["after"]["fields"]["slots"], "1");
    assert_eq!(plan["after"]["fields"]["placement"], "explicit");
    assert_eq!(plan["after"]["fields"]["included_minutes"], "75");
    assert_eq!(plan["after"]["fields"]["repo"], "team/two");
    assert_eq!(plan["provider"], "ci-login");
    assert_eq!(plan["runner"]["minute_rate"], 2.0);
    for k in ["auth=environment", "included_minutes=100", "provider_tags=region=east", "client_id=Iv1.abc"] {
        refused(xt(dir, &args).args(["--apply", "--set", k]));
    }
    assert_eq!(fs::read_to_string(&path).unwrap(), before);
    ok(xt(dir, &args).arg("--apply"));
    let saved = fs::read_to_string(&path).unwrap();
    assert!(saved.starts_with(&before));
    let cfg = config(dir);
    assert_eq!(cfg["providers"].as_table().unwrap().len(), 1);
    assert_eq!(cfg["targets"]["batch"]["provider"].as_str(), Some("ci-login"));
    assert_eq!(cfg["targets"]["ci"]["slots"].as_integer(), Some(4));
    refused(xt(dir, &args).arg("--apply"));
    for name in ["ci", "batch"] {
        for field in ["auth=environment", "provider_tags=", "included_minutes=1"] {
            refused(&mut xt(dir, &["edit-connection", name, "--set", field, "--apply"]));
        }
    }
    assert_eq!(fs::read_to_string(&path).unwrap(), saved);
    ok(&mut xt(dir, &["edit-connection", "batch", "--set", "slots=2", "--apply"]));
    assert_eq!(config(dir)["targets"]["batch"]["slots"].as_integer(), Some(2));
    let result = ok(&mut xt(dir, &["disconnect", "ci", "--apply"]));
    assert_eq!(result["shared_with"], json!(["batch"]));
    assert!(result["retained_login"].is_null());
    assert_eq!(config(dir)["providers"], cfg["providers"]);
    ok(&mut xt(dir, &["reuse-connection", "batch", "third", "--set", "repo=team/three", "--apply"]));
    ok(&mut xt(dir, &["disconnect", "batch", "--apply"]));
    ok(&mut xt(dir, &["edit-connection", "third", "--set", "auth=environment", "--apply"]));
    assert_eq!(config(dir)["targets"]["third"]["provider"].as_str(), Some("ci-login"));
    ok(&mut xt(dir, &["disconnect", "third", "--apply"]));
    assert!(!config(dir).contains_key("providers"));
    assert!(fs::read_to_string(&path).unwrap().contains("# keep this"));
}

#[test]
fn reuse_keeps_adapter_trust_settings_and_leaves_new_warm_pools_off() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    for (service, fields) in [
        (
            "external",
            vec![
                "adapter=/not/installed",
                "account=one",
                "token_env=FLEET_TOKEN",
                "user=builder",
                "work_dir=/work/build",
                "platform=linux-arm64",
                "warm=one-slot",
                "warm_hours=09:00-12:00",
                "offer=size=small",
                "max_job_minutes=10",
                "included_minutes=45",
            ],
        ),
        (
            "executor",
            vec![
                "adapter=/not/installed",
                "account=one",
                "token_env=FLEET_TOKEN",
                "runtime=container",
                "offer=size=small",
                "max_job_minutes=10",
                "included_minutes=45",
            ],
        ),
        ("circleci", vec!["repo=team/ci", "project=circleci/team/ci", "definition_id=test", "included_minutes=45"]),
        (
            "docker",
            vec![
                "client=/bin/docker",
                "socket=/tmp/docker.sock",
                "image=sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            ],
        ),
    ] {
        let mut c = xt(dir, &["connect", service]);
        for f in fields {
            c.args(["--set", f]);
        }
        ok(&mut c);
        let old = config(dir);
        let args = ["reuse-connection", service, "new", "--apply"];
        for f in [
            "adapter=/tmp/other",
            "account=two",
            "client=/tmp/other",
            "included_minutes=90",
            "runtime=vm",
            "token_env=OTHER",
        ] {
            refused(xt(dir, &args).args(["--set", f]));
        }
        let mut create = xt(dir, &args);
        if matches!(service, "executor" | "external") {
            create.args(["--set", "offer=size=big|size=medium"]);
        }
        ok(&mut create);
        let current = config(dir);
        assert_eq!(current["providers"], old["providers"]);
        assert_eq!(current["targets"]["new"]["provider"], old["targets"][service]["provider"]);
        assert!(current["targets"]["new"].get("warm").is_none());
        assert!(current["targets"]["new"].get("warm_hours").is_none());
        ok(&mut xt(dir, &["disconnect", "new", "--apply"]));
        assert_eq!(config(dir), old);
    }
    ok(&mut xt(dir, &["connect", "local"]));
    refused(&mut xt(dir, &["reuse-connection", "local", "copy", "--apply"]));
}

#[test]
fn boat_ci_runner_labels_take_boats_options_and_keep_the_size_rate() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let connect = |label: &str| {
        xt(dir, &["connect", "boat-ci", "--set", "repo=org/project", "--set", &format!("runs_on={label}"), "--dry-run"])
    };
    for (label, rate, vcpus) in [
        ("boat-small", 0.5, "2"),
        ("boat", 1.0, "4"),
        ("boat-large/debug", 2.0, "8"),
        ("boat-xlarge/from=warm-cache", 5.56, "16"),
        ("boat/from=base/debug", 1.0, "4"),
    ] {
        let receipt = ok(&mut connect(label));
        let target = &receipt["targets"][0];
        assert_eq!(target["github"]["runner"], label);
        assert_eq!(target["github"]["minute_rate"].as_f64().unwrap(), rate);
        let tags = target["tags"].as_array().unwrap();
        assert!(tags.contains(&json!("pool=boat-ci")) && tags.contains(&json!(format!("vcpus={vcpus}"))), "{tags:?}");
    }
    for label in ["boat/keep", "boat/from=", "boat/from=a b", "boat/debug=1", "boat//debug"] {
        refused(&mut connect(label));
    }
    // A label boat doesn't document is a custom runner without presets.
    let receipt = ok(&mut connect("boat-gpu"));
    assert!(
        receipt["targets"][0]["tags"].as_array().unwrap().iter().all(|t| !t.as_str().unwrap().starts_with("pool="))
    );
    ok(&mut xt(dir, &["connect", "boat-ci", "--set", "repo=org/project", "--set", "runs_on=boat-large/debug"]));
    let change = ok(&mut xt(dir, &["edit-connection", "boat-ci", "--set", "runs_on=boat-small", "--apply"]));
    assert_eq!(change["runner"]["previous_rate"], 2.0);
    assert_eq!(change["runner"]["minute_rate"], 0.5);
}

#[test]
fn connect_ec2_stores_an_aws_driver_pool_with_its_scheduler_role_and_keeps_the_ssh_card() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let role = "scheduler_role=arn:aws:iam::123456789012:role/crosstown-scheduler";
    let base = [
        "connect",
        "ec2",
        "--name",
        "builds",
        "--set",
        "account=team",
        "--set",
        role,
        "--set",
        "included_minutes=60",
        "--set",
        "max_job_minutes=10",
        "--set",
        "minute_rate=2.5",
    ];
    let offers = "offer=region=us-east-1,type=c7g.large,arch=arm64|region=eu-west-1,type=c7g.large,arch=arm64";
    let receipt = ok(xt(dir, &base).args(["--set", offers, "--dry-run"]));
    let target = &receipt["targets"][0];
    assert_eq!(target["kind"], "external");
    assert_eq!(target["provider"], "aws-builds");
    assert_eq!(
        target["offers"],
        json!(["arch=arm64,region=us-east-1,type=c7g.large", "arch=arm64,region=eu-west-1,type=c7g.large"])
    );
    assert_eq!(target["adapter_limits"]["minute_rate"], 2.5);
    assert_eq!(target["adapter_limits"]["machine"]["pinned_ssh"], true);
    assert_eq!(target["login"]["provider"], "aws-builds");
    assert!(!dir.join("cfg/targets.toml").exists());
    for bad in [
        "offer=region=cn-north-1,type=t3.micro,arch=x86_64",
        "offer=region=us-east-1,type=mac2.metal,arch=arm64",
        "offer=region=us-east-1,type=t3.micro",
        "offer=size=large",
        "scheduler_role=arn:aws:iam::123:role/x",
        "account=../x",
        "included_minutes=5",
    ] {
        refused(xt(dir, &base).args(["--set", bad, "--dry-run"]));
    }
    // A rate is the member's to set: Crosstown reads no AWS prices.
    let unrated: Vec<&str> = base.iter().copied().filter(|a| *a != "minute_rate=2.5").collect();
    refused(xt(dir, &unrated[..unrated.len() - 1]).arg("--dry-run"));
    ok(&mut xt(dir, &base));
    let cfg = config(dir);
    let provider = &cfg["providers"]["aws-builds"];
    assert_eq!(provider["machine"]["driver"].as_str(), Some("aws"));
    assert_eq!(provider["machine"]["account"].as_str(), Some("team"));
    let env: Vec<&str> = provider["machine"]["env"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
    assert_eq!(env, ["AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY", "AWS_SESSION_TOKEN"]);
    assert_eq!(
        provider["machine"]["scheduler_role"].as_str(),
        Some("arn:aws:iam::123456789012:role/crosstown-scheduler")
    );
    assert_eq!(provider["machine"]["pinned_ssh"].as_bool(), Some(true));
    assert_eq!(provider["login"]["token_env"].as_str(), Some("AWS_SECRET_ACCESS_KEY"));
    let t = &cfg["targets"]["builds"];
    assert_eq!(t["work_dir"].as_str(), Some("/home/crosstown/work"));
    assert_eq!(t["offer"]["region"].as_str(), Some("us-east-1"));
    assert_eq!(t["minute_rate"].as_float(), Some(2.5));
    // The saved connection reads back as the same choices, so it edits cleanly.
    let change = ok(&mut xt(dir, &["edit-connection", "builds", "--set", "minute_rate=3", "--apply"]));
    assert!(change.to_string().contains('3'), "{change}");
    assert_eq!(config(dir)["targets"]["builds"]["minute_rate"].as_float(), Some(3.0));
    // A profile with static keys in place of a stored sign-in.
    let mut profile: Vec<&str> = base.to_vec();
    profile[3] = "keyed";
    ok(xt(dir, &profile).args(["--set", "auth=profile", "--set", "profile=ci"]));
    let cfg = config(dir);
    assert_eq!(cfg["providers"]["aws-keyed"]["machine"]["profile"].as_str(), Some("ci"));
    assert!(cfg["providers"]["aws-keyed"].get("login").is_none());
    ok(&mut xt(dir, &["edit-connection", "keyed", "--set", "max_job_minutes=12", "--apply"]));
    let shown = ok(&mut xt(dir, &["connections"]));
    let cards = shown["services"].as_array().unwrap();
    let card = cards.iter().find(|s| s["id"] == "ec2").unwrap();
    assert_eq!(card["driver"], "aws");
    assert_eq!(card["route"], "Built-in API");
    assert!(card["fields"].as_array().unwrap().iter().all(|f| f["key"] != "adapter" && f["key"] != "token_env"));
    // Existing EC2 instances still connect over SSH.
    assert_eq!(cards.iter().find(|s| s["id"] == "aws").unwrap()["kind"], "ssh");
}

#[test]
fn connect_boat_stores_a_driver_pool_with_the_largest_sizes_rate_and_no_adapter() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let base =
        ["connect", "boat", "--set", "account=team", "--set", "included_minutes=60", "--set", "max_job_minutes=10"];
    let receipt = ok(xt(dir, &base).args(["--set", "offer=size=large|size=default", "--dry-run"]));
    let target = &receipt["targets"][0];
    assert_eq!(target["kind"], "external");
    assert_eq!(target["provider"], "boat-boat");
    assert_eq!(target["offers"], json!(["size=large", "size=default"]));
    assert_eq!(target["adapter_limits"]["minute_rate"], 2.0);
    assert_eq!(target["adapter_limits"]["machine"]["pinned_ssh"], true);
    assert_eq!(target["login"]["provider"], "boat-boat");
    assert!(!dir.join("cfg/targets.toml").exists());
    for bad in [
        "offer=size=huge",
        "offer=region=eu",
        "offer=size=large|region=eu",
        "token_env=PWD",
        "account=../x",
        "included_minutes=5",
    ] {
        refused(xt(dir, &base).args(["--set", bad, "--dry-run"]));
    }
    ok(&mut xt(dir, &base));
    let cfg = config(dir);
    let provider = &cfg["providers"]["boat-boat"];
    assert_eq!(provider["machine"]["driver"].as_str(), Some("boat"));
    assert_eq!(provider["machine"]["account"].as_str(), Some("team"));
    assert_eq!(provider["machine"]["env"].as_array().unwrap()[0].as_str(), Some("BOAT_TOKEN"));
    assert_eq!(provider["machine"]["pinned_ssh"].as_bool(), Some(true));
    assert!(provider["machine"].get("protocol").is_none() && provider["machine"].get("api_url").is_none());
    assert_eq!(provider["login"]["token_env"].as_str(), Some("BOAT_TOKEN"));
    let t = &cfg["targets"]["boat"];
    assert_eq!(t["work_dir"].as_str(), Some("/tmp/crosstown"));
    assert!(t.get("minute_rate").is_none_or(|r| r.as_float() == Some(1.0)));
    assert!(t.get("user").is_none() && t.get("arch").is_none());
    // The saved connection reads back as the same choices, so it edits cleanly.
    let change = ok(&mut xt(dir, &["edit-connection", "boat", "--set", "offer=size=xlarge", "--apply"]));
    assert!(change.to_string().contains("xlarge"), "{change}");
    let cfg = config(dir);
    assert_eq!(cfg["targets"]["boat"]["minute_rate"].as_float(), Some(0.2 / 0.036));
    let shown = ok(&mut xt(dir, &["connections"]));
    let card = shown["services"].as_array().unwrap().iter().find(|s| s["id"] == "boat").unwrap();
    assert_eq!(card["driver"], "boat");
    assert!(card["fields"].as_array().unwrap().iter().all(|f| f["key"] != "adapter"));
}
