use super::*;
use crate::external::watchdog::Policy;
use ring::signature::{Ed25519KeyPair, KeyPair};

fn fixture() -> (Config, Ed25519KeyPair) {
    let key = identity::ephemeral().unwrap();
    let config = Config {
        binding: Binding {
            account: "primary".into(),
            name: format!("xt-{}", "a".repeat(32)),
            lease: "run-a".into(),
            id: "box-id".into(),
            watchdog: Policy {
                version: 1,
                socket: "/private/beat".into(),
                public_key: identity::hex(key.public_key().as_ref()),
                started: 100,
                expires_at: 250,
                uptime_until: 220,
                ttl: 20,
            },
        },
        stop: vec![],
        booted_at: None,
        budget_until: None,
        startup_secs: Some(40),
    };
    (config, key)
}

fn frame(binding: &Binding, key: &Ed25519KeyPair, issued: u64) -> [u8; FRAME] {
    let mut frame = [0; FRAME];
    frame[..8].copy_from_slice(&issued.to_be_bytes());
    frame[8..].copy_from_slice(key.sign(&binding.payload(issued).unwrap()).as_ref());
    frame
}

#[test]
fn heartbeat_is_bound_to_one_rental_and_uses_issue_time_not_arrival() {
    let (config, key) = fixture();
    let mut j = Journal::new(&config);
    let b = &config.binding;
    let valid = frame(b, &key, 120);
    for mutate in [
        |b: &mut Binding| b.id.push('2'),
        |b: &mut Binding| b.lease.push('2'),
        |b: &mut Binding| b.name.push('2'),
        |b: &mut Binding| b.account.push('2'),
        |b: &mut Binding| b.watchdog.expires_at += 1,
    ] {
        let mut foreign = b.clone();
        mutate(&mut foreign);
        assert!(j.renew(&frame(&foreign, &key, 120), 125).is_err());
    }
    assert!(j.renew(&frame(b, &identity::ephemeral().unwrap(), 120), 125).is_err());
    assert!(j.renew(&frame(b, &key, 126), 125).is_err());
    assert!(j.renew(&frame(b, &key, 105), 125).is_err());
    assert_eq!(j.last, None);
    assert_eq!(j.renew(&valid, 125).unwrap(), 120);
    assert_eq!(j.lease_until, 140);
    assert!(j.renew(&valid, 130).is_err());
    assert!(j.renew(&frame(b, &key, 119), 130).is_err());
    assert_eq!(j.lease_until, 140);
    assert_eq!(j.renew(&frame(b, &key, 138), 139).unwrap(), 138);
    assert_eq!(j.lease_until, 158);
    assert!(j.renew(&frame(b, &key, 158), 158).is_err());
    assert_eq!(j.stopping, Some(Reason::Lease));
}

#[test]
fn hard_deadlines_and_clock_rollback_are_terminal_even_after_restart() {
    let (mut cfg, key) = fixture();
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state");
    for (budget, limit, reason) in [(None, 220, Reason::Uptime), (Some(200), 200, Reason::Budget)] {
        cfg.budget_until = budget;
        let mut j = Journal::new(&cfg);
        for now in (110..limit).step_by(10) {
            j.renew(&frame(&cfg.binding, &key, now), now).unwrap();
        }
        j.save(&path).unwrap();
        let mut recovered: Journal = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(recovered.renew(&frame(&cfg.binding, &key, limit), limit).is_err());
        assert_eq!(recovered.expire(limit + 1), Some(reason));
        assert_eq!(recovered.expire(101), Some(reason));
    }
    let mut j = Journal::new(&cfg);
    assert_eq!(j.expire(139), None);
    assert_eq!(j.expire(140), Some(Reason::Lease));
    let mut j = Journal::new(&cfg);
    assert_eq!(j.expire(125), None);
    assert_eq!(j.expire(120), Some(Reason::Clock));
}
