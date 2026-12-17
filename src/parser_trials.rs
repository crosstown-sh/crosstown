//! Deterministic, offline mutation tests. Every parser starts from a
//! known-good synthetic input. Rejections are expected, panics are not.

pub(crate) fn exercise(seed: &[u8], check: impl Fn(&[u8]) -> bool) {
    assert!(check(seed), "seed must reach the success path");
    assert!(!check(&[]), "empty input should not be a complete result");
    for i in 0..seed.len() {
        check(&seed[..i]);
    }
    for len in [1023, 1024, 1025, 4096] {
        let mut padded = seed.to_vec();
        padded.resize(len - 1, b' ');
        padded.push(b'\n');
        check(&padded);
    }
    let rounds = std::env::var("XT_PARSER_ROUNDS").map_or(256, |s| s.parse::<usize>().unwrap());
    assert!((1..=100_000).contains(&rounds));
    let mut state = 0xa1f4_d37b_6c82_159eu64;
    let mut pick = |n: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state as usize) % n
    };
    let fragments: &[&[u8]] = &[
        b"\0",
        b"\n",
        b"\xff",
        b"\"",
        b"\\",
        b"[]",
        b"{}",
        b"..",
        b":",
        b"1e309",
        b"-1",
        b"false",
        b"null",
        b"&amp;",
        "é".as_bytes(),
    ];
    for round in 0..rounds {
        let mut input = seed.to_vec();
        for _ in 0..=pick(4) {
            let pos = pick(input.len());
            let end = pos + 1 + pick(input.len() - pos);
            match pick(5) {
                0 => input[pos] ^= 1 << pick(8),
                1 => input[pos] = pick(256) as u8,
                2 => input.extend_from_within(pos..end),
                3 => {
                    input.drain(pos..end);
                }
                _ => {
                    input.splice(pos..pos, fragments[pick(fragments.len())].iter().copied());
                }
            }
            if input.is_empty() || input.len() >= 4096 {
                break;
            }
        }
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| check(&input))).is_err() {
            panic!("parser trial failed at round {round} with synthetic input {input:?}");
        }
    }
}

#[test]
fn parser_trial_config() {
    exercise(b"[targets.desk]\nkind='local'\nslots=1\nauto=false\n", |bytes| {
        let Ok(text) = std::str::from_utf8(bytes) else { return false };
        let Ok(cfg) = crate::config::Config::parse(text) else { return false };
        assert!(!cfg.targets.is_empty());
        for (name, target) in &cfg.targets {
            assert!(crate::config::valid_name(name));
            assert!((1..=65536).contains(&target.capacity()));
        }
        true
    });
}
