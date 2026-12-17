use super::*;

const NOW: u64 = 1_796_143_690;
const CFG: &str = r#"[targets.a]
kind="oracle"
instance="first"
tenancy="account"
region="test"
user="test"
fingerprint="f"
lease="lease"
host="host"
work_dir="/srv/xt"
budget=38
currency="GBP"
core_hour=0.007987
gb_hour=0.00119805
shapes=[{ocpus=16,memory_gbs=32},{ocpus=8,memory_gbs=16}]
"#;
const PLAN: &str = "oracle_allowance={ocpu_hours=3000,gb_hours=18000,ocpu_sku='B93297',memory_sku='B93298'}\n";

fn hours(cpu: f64, mem: f64) -> Hours {
    Hours { ocpu_hours: cpu, gb_hours: mem }
}
fn setup() -> (Config, tempfile::TempDir, State) {
    let cfg =
        Config::parse(&format!("{CFG}{PLAN}{}", CFG.replace("targets.a", "targets.b").replace("first", "second")))
            .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let state = State::at(dir.path().to_path_buf()).unwrap();
    (cfg, dir, state)
}
fn read(cfg: &Config, state: &State) -> Balance {
    balances(cfg, state, &[], NOW).unwrap().remove("a").unwrap()
}
fn report(cfg: &Config, state: &State, values: &[(&str, Hours)], now: u64) {
    let mut snapshot = usage::Snapshot::load(state, &cfg.targets["a"], &time::month(now)).unwrap();
    snapshot.update(now, Ok(values.iter().map(|(k, v)| (usage::resource(k), *v)).collect()));
    let key = usage::key(&cfg.targets["a"], &time::month(now)).unwrap();
    std::fs::write(state.root.join(format!("{key}.json")), serde_json::to_vec(&snapshot).unwrap()).unwrap();
}
fn close(a: f64, b: f64) {
    assert!((a - b).abs() < 1e-8, "{a} vs {b}")
}
#[test]
fn independent_boundaries_and_effective_cutoff() {
    let (cfg, _dir, state) = setup();
    assert_eq!(cfg.targets["b"].oracle_pool.as_deref(), Some("a"));
    let fallback = read(&cfg, &state);
    assert_eq!(fallback.source, "list_price");
    let size = hours(16., 32.);
    close(fallback.cost(size, false), 0.1661296);
    report(&cfg, &state, &[("first", Hours::default())], NOW);
    let b = read(&cfg, &state);
    close(b.cost(hours(3000., 18000.), false), 0.);
    close(b.cost(hours(3001., 50.), false), 0.007987);
    close(b.cost(hours(1., 18001.), false), 0.00119805);
    close(b.cost(hours(3001., 18001.), false), 0.00918505);
    let cost = |h: f64| b.cost(hours(16. * h, 32. * h), false);
    close(cost(187.5), 0.);
    assert!(cost(188.) > 0. && cost(484.) < 38. && cost(485.) > 38.);
    let mut projection = b.clone();
    projection.reserve(hours(2992., 17984.));
    close(projection.cost(size, false), 8. * 0.007987 + 16. * 0.00119805);
    close(projection.cost(size, true), 0.);
}
#[test]
fn legacy_ledger_mixed_sizes_lag_outside_and_failed_refresh() {
    let (cfg, _dir, state) = setup();
    let row = serde_json::json!({"run":"r1","target":"a","provider":"a","seconds":3600,"core_seconds":57600,"gb_seconds":115200,"billed_minutes":0.1661296});
    std::fs::write(state.root.join("ledger/2026-12.jsonl"), format!("{row}\n")).unwrap();
    let s = Session {
        id: "old".into(),
        started: NOW - 3600,
        ocpus: 8.,
        memory_gbs: 16.,
        may_have_run: true,
        bound: NOW + 3600,
        holder: None,
    };
    super::super::write_session(&state, "b", &s).unwrap();
    report(
        &cfg,
        &state,
        &[("first", hours(12., 24.)), ("second", hours(1., 2.)), ("other", hours(2980., 100.))],
        NOW - 15,
    );
    report(&cfg, &state, &[("first", hours(2., 4.)), ("other", hours(2500., 99.))], NOW);
    let b = read(&cfg, &state);
    assert_eq!(b.local, hours(24., 48.));
    assert_eq!(b.usage, hours(3004., 148.));
    assert_eq!(b.outside, hours(2980., 100.));
    assert_eq!(b.free_used, hours(3000., 148.));
    assert_eq!(b.reserved, hours(8., 16.));
    close(b.estimated_charge, 4. * 0.007987);
    close(b.remaining, 38. - 12. * 0.007987);
    let later = balances(&cfg, &state, &[], NOW + 301).unwrap().remove("a").unwrap();
    assert_eq!(later.source, "list_price");
    close(later.estimated_charge, later.gross);
    let key = usage::key(&cfg.targets["a"], &time::month(NOW)).unwrap();
    let mut bad = usage::Snapshot::load(&state, &cfg.targets["a"], &time::month(NOW)).unwrap();
    bad.update(NOW, Err(anyhow::anyhow!("unavailable")));
    std::fs::write(state.root.join(format!("{key}.json")), serde_json::to_vec(&bad).unwrap()).unwrap();
    let b = read(&cfg, &state);
    assert_eq!(b.source, "list_price");
    close(b.estimated_charge, b.gross);
    assert_eq!(b.outside, hours(2980., 100.));
}
#[test]
fn leap_month_session_split_is_idempotent_and_does_not_carry_credit() {
    let (cfg, _dir, state) = setup();
    let boundary = 951_868_800;
    assert_eq!(next_month(boundary - 1), boundary);
    report(&cfg, &state, &[("first", hours(100., 200.))], boundary - 1);
    let s = Session {
        id: "r".into(),
        started: boundary - 600,
        ocpus: 8.,
        memory_gbs: 16.,
        may_have_run: true,
        bound: boundary + 1200,
        holder: None,
    };
    for _ in 0..2 {
        super::super::write_session(&state, "a", &s).unwrap();
        let b = balances(&cfg, &state, &[], boundary + 300).unwrap().remove("a").unwrap();
        assert_eq!(b.source, "list_price");
        super::super::close_session(&state, "a", &cfg.targets["a"], &s, boundary + 900).unwrap();
    }
    for (month, secs) in [("2000-02", 600), ("2000-03", 900)] {
        let l = state.ledger(month).unwrap();
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].seconds, secs);
        close(l[0].core_seconds.unwrap(), secs as f64 * 8.);
    }
}
#[test]
fn opt_in_is_tenancy_scoped_and_validated() {
    let t = Config::parse(CFG).unwrap();
    assert!(t.targets["a"].oracle_pool.is_none());
    let (cfg, _dir, _state) = setup();
    assert_eq!(cfg.targets["a"].oracle_allowance, cfg.targets["b"].oracle_allowance);
    let alt = CFG.replace("targets.a", "targets.b").replace("first", "second");
    for extra in [
        alt.replace("budget=38", "budget=39"),
        format!("{alt}{}", PLAN.replace("3000", "4000")),
        alt.replace("second", "first"),
    ] {
        assert!(Config::parse(&format!("{CFG}{PLAN}{extra}")).is_err());
    }
    let other = Config::parse(&format!("{CFG}{PLAN}{}", alt.replace("account", "separate"))).unwrap();
    assert!(other.targets["b"].oracle_pool.is_none());
    for bad in ["-1", "nan", "inf"] {
        assert!(Config::parse(&format!("{CFG}{}", PLAN.replace("3000", bad))).is_err());
    }
}
