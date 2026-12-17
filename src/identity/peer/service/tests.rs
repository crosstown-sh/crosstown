use super::*;
use crate::identity::{self, Pin, Roster};
use std::os::unix::fs::{PermissionsExt, symlink};

fn settings(admin: &str, caller: &str) -> String {
    format!(
        r#"admin = "{admin}"
target = "desk"
relay = "192.168.1.9:4765"
allow_keys = ["{caller}"]
[queue]
slots = 2
hours = "19:00-08:00"
"#
    )
}

fn put(dir: &Path, file: &str, bytes: &[u8]) -> Result<()> {
    let path = dir.join(file);
    fs::write(&path, bytes)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o400))?;
    Ok(())
}

#[test]
fn worker_pairs_with_the_pinned_admin_restarts_and_obeys_revocation() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let parent = tmp.path().canonicalize()?;
    let state = State::at(parent.join("state"))?;
    let owner = State::at(parent.join("owner"))?;
    let admin = key::pair(&[42; 32])?;
    let device = key::pair(&[43; 32])?;
    let pin = Pin { admin: key::public(&admin), device: key::public(&device) };
    let roster = Roster::signed(&admin, 1, vec![pin.device.clone()])?;
    identity::install(&owner, &pin, &roster)?;
    let mut operator = Vault::Memory(Default::default());
    if let Vault::Memory(keys) = &mut operator {
        keys.insert(pin.admin.clone(), Zeroizing::new([42; 32]));
    }
    let credentials = parent.join("credentials");
    fs::create_dir(&credentials)?;
    put(&credentials, "device", &[44; 32])?;
    let public = key::public(&key::pair(&[44; 32])?);
    let wrong = key::public(&key::ephemeral()?);
    let enroll = |expected: &str| -> Result<()> {
        put(&credentials, "worker.toml", settings(expected, &pin.device).as_bytes())?;
        let (_, mut vault) = read_identity(&credentials)?;
        assert!(vault.initialize(&state).is_err());
        let incoming = vault.listen(&state, "127.0.0.1:0".parse()?)?;
        assert_eq!(incoming.public_key(), public);
        let addr = incoming.address()?;
        let code = Zeroizing::new(incoming.display_code().replace('-', ""));
        let result = std::thread::scope(|scope| {
            let worker = scope.spawn(|| incoming.wait(&state, Box::new(|| false)));
            let added = operator.authorize(&owner, addr, None, || Ok(code), Box::new(|| false));
            assert_eq!(added.unwrap(), public);
            worker.join().unwrap()
        });
        fs::remove_file(credentials.join("worker.toml"))?;
        result.map(|_| ())
    };
    assert!(enroll(&wrong).unwrap_err().to_string().contains("unexpected pairing administrator"));
    assert!(Authority::open(&state)?.current.is_none());
    assert!(state.root.join("pending-device.json").is_file());
    enroll(&pin.admin)?;
    assert!(!state.root.join("pending-device.json").exists());
    put(&credentials, "worker.toml", settings(&pin.admin, &pin.device).as_bytes())?;
    let (mut config, vault) = read_identity(&credentials)?;
    let auth = Authority::open(&state)?;
    assert_eq!(key::public(&config.authorize(&auth, &vault)?), public);
    let queue = config.queue_policy(&state.root)?;
    assert!(!queue.contains(&public) && !queue.contains(&pin.admin));
    let work = parent.join("work");
    let image = include_bytes!("../../../../examples/vm/provider.toml");
    prepare(&work, &queue, image)?;
    assert_eq!(worker_queue::direct_policy(&work, &state)?, ("desk".into(), 2, false, worker_queue::Runtime::Vm));
    assert_eq!(fs::metadata(work.join("vm.toml"))?.permissions().mode() & 0o777, 0o600);
    let hostile = queue.replace("\"vm\"", "\"host\"");
    assert_ne!(queue, hostile);
    assert!(prepare(&work, &hostile, image).is_err());
    assert!(prepare(&work, &queue, b"invalid").is_err());
    assert_eq!(fs::read_to_string(work.join("queue.toml"))?, queue);
    config.admin = wrong.clone();
    assert!(config.authorize(&auth, &vault).is_err());
    config.admin = pin.admin.clone();
    config.allow_keys = vec![wrong];
    assert!(config.authorize(&auth, &vault).is_err());
    config.allow_keys = vec![pin.device.clone()];
    fs::remove_file(credentials.join("device"))?;
    put(&credentials, "device", &[45; 32])?;
    let (_, other) = read_identity(&credentials)?;
    assert!(config.authorize(&auth, &other).is_err());
    let removed = Roster::signed(&admin, 10, vec![pin.device])?;
    identity::update(&auth.root, &auth.current.as_ref().unwrap().0, &removed)?;
    assert!(config.authorize(&Authority::open(&state)?, &vault).is_err());
    Ok(())
}

#[test]
fn credential_must_be_private_regular_and_exactly_one_seed() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path();
    put(dir, "worker.toml", settings("admin", "caller").as_bytes())?;
    assert!(read_identity(dir).is_err());
    for seed in [vec![0; 32], vec![1; 31], vec![2; 33]] {
        put(dir, "device", &seed)?;
        assert!(read_identity(dir).is_err());
        fs::remove_file(dir.join("device"))?;
    }
    put(dir, "key", &[12; 32])?;
    symlink("key", dir.join("device"))?;
    assert!(read_identity(dir).is_err());
    fs::remove_file(dir.join("device"))?;
    fs::rename(dir.join("key"), dir.join("device"))?;
    fs::set_permissions(dir.join("device"), fs::Permissions::from_mode(0o644))?;
    assert!(read_identity(dir).is_err());
    Ok(())
}

#[test]
fn service_settings_refuse_public_addresses_weaker_runtimes_and_unsigned_access() -> Result<()> {
    let admin = key::public(&key::ephemeral()?);
    let client = key::public(&key::ephemeral()?);
    let valid = settings(&admin, &client);
    for bad in [
        valid.replace("192.168.1.9", "0.0.0.0"),
        valid.replace("192.168.1.9", "203.0.113.1"),
        valid.replace(":4765", ":0"),
        valid.replace(&client, &admin),
        valid.replace(&client, "not-a-key"),
        valid.replace(&client, &format!("{client}\",\"{client}")),
        format!("{valid}minimum_runtime='host'"),
        format!("{valid}minimum_runtime='container'"),
        format!("{valid}ssh_keys=['{client}']"),
        format!("{valid}[queue.trust]\ntarget='foreign'"),
    ] {
        let config: Settings = toml::from_str(&bad)?;
        assert!(config.queue_policy(Path::new("/var/lib/demo")).is_err(), "{bad}");
    }
    Ok(())
}

#[test]
fn lending_is_an_explicit_signed_vm_policy_with_whole_machine_limits() -> Result<()> {
    let admin = key::public(&key::ephemeral()?);
    let client = key::public(&key::ephemeral()?);
    let tmp = tempfile::tempdir()?;
    let valid = settings(&admin, &client).replace(
        "hours = \"19:00-08:00\"",
        r#"
[lend]
cpu=4
mem="4G"
cache_disk="16G"
idle_for="10m"
hours="19:00-08:00"
on_battery=false
runtime="vm"
yield_after="45s""#,
    );
    let queue = |source: &str| toml::from_str::<Settings>(source)?.queue_policy(tmp.path());
    let text = queue(&valid)?;
    let (lend, slots) = worker_queue::service_policy(&text)?.context("missing lending policy")?;
    assert_eq!((slots, lend.idle_for, lend.grace().as_secs()), (2, 600, 45));
    let vm = include_str!("../../../../examples/vm/provider.toml");
    let engine = worker_vm::service_engine(vm)?;
    engine.check_lending(lend, slots)?;
    for bad in [
        valid.replace("10m", "0s"),
        valid.replace("45s", "0"),
        valid.replace("45s", "-5s"),
        valid.replace("on_battery=false", "on_battery=true"),
        valid.replace("runtime=\"vm\"", "runtime=\"container\""),
        valid.replace("[lend]", "idle_for='1h'\n[lend]"),
        valid.replace("[lend]", "[queue.lend]"),
        valid.replace("[lend]", "minimum_runtime='host'\n[lend]"),
        valid.replace("cpu=4", "cpu=0"),
    ] {
        assert!(queue(&bad).is_err(), "{bad}");
    }
    for too_small in [
        valid.replace("cpu=4", "cpu=3"),
        valid.replace("4G", "4095M"),
        valid.replace("16G", "16383M"),
        valid.replace("slots = 2", "slots = 3"),
    ] {
        let (p, n) = worker_queue::service_policy(&queue(&too_small)?)?.unwrap();
        assert!(engine.check_lending(p, n).is_err());
    }
    // Copying the generated policy into a normal SSH work directory must
    // never opt that host in to lending.
    fs::write(tmp.path().join("queue.toml"), text)?;
    assert!(worker_queue::lending_policy(tmp.path()).is_err());
    assert!(worker_queue::service_policy(&queue(&settings(&admin, &client))?)?.is_none());
    Ok(())
}
