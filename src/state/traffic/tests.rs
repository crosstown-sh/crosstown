use super::*;
use std::fs;

#[test]
fn long_session_splits_bytes_at_utc_boundary_and_counts_opening_once() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let state = State::at(tmp.path().to_owned())?;
    let mut meter = Meter::new(&state, "box", "peer", true, 100, 50);
    meter.month = "2000-02".into();
    meter.day = 951_868_799 / 86400;
    meter.observe(951_868_799, Counts { launch_channels: 1, sent_bytes: 42, ..Default::default() });
    meter.flush(false)?;
    meter.observe(951_868_799, Counts { received_bytes: 20, ..Default::default() });
    meter.observe(951_868_800, Counts { received_bytes: 83, ..Default::default() });
    drop(meter);
    assert_eq!(
        Month::load(&state, "2000-02").totals()["box"].relay,
        Counts { connections: 1, launch_channels: 1, sent_bytes: 142, received_bytes: 70 }
    );
    assert_eq!(
        Month::load(&state, "2000-03").totals()["box"].relay,
        Counts { received_bytes: 83, ..Default::default() }
    );
    assert!(Month::load(&state, "2000-04").totals().is_empty());
    let cfg = config::Config::parse("[targets.local]\nkind='local'\nslots=1\n")?;
    let report = serde_json::to_value(state.usage_report(&cfg, "2000-02")?)?;
    assert_eq!(report["traffic"]["box"]["relay"]["launch_channels"], 1);
    assert!(report["targets"].get("box").is_none());
    Ok(())
}

#[test]
fn concurrent_workers_share_deltas_while_live_cards_follow_the_device_pin() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let state = State::at(tmp.path().to_owned())?;
    let id = "11".repeat(32);
    let cfg = config::Config::parse(&format!(
        "[targets.box]\nkind='xtd'\nhost='127.0.0.1:4321'\nworker_device='{id}'\nworker_queue=true\nwork_dir='/work'\nslots=1\n"
    ))?;
    let target = cfg.target("box")?;
    std::thread::scope(|s| {
        for i in 0..36 {
            let (state, id) = (&state, &id);
            s.spawn(move || {
                let mut meter = Meter::new(state, "box", id, i % 2 == 0, 101, 202);
                meter.launch();
                meter.bytes(3, 4);
                meter.flush(false).unwrap();
                meter.bytes(5, 6);
            });
        }
    });
    let month = time::month(time::now_s());
    let counters = Month::load(&state, &month);
    let expected = Counts { connections: 18, launch_channels: 18, sent_bytes: 18 * 109, received_bytes: 18 * 212 };
    assert_eq!(counters.target("box", target), Some(&Traffic { direct: expected, relay: expected }));
    assert!(counters.target("other", target).is_none());
    drop(Meter::new(&state, "box", "replacement", true, 1, 2));
    let counters = Month::load(&state, &month);
    assert_eq!(counters.target("box", target).unwrap().relay, expected);
    assert_eq!(counters.totals()["box"].relay.connections, 19);
    Ok(())
}

#[test]
fn a_busy_writer_defers_a_delta_and_a_corrupt_file_is_preserved() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let state = State::at(tmp.path().to_owned())?;
    let guard = state.lock("ssh/traffic.lock")?;
    let mut meter = Meter::new(&state, "studio", "peer", false, 12, 90);
    let month = meter.month.clone();
    meter.last -= Duration::from_secs(10);
    meter.bytes(20, 40);
    assert!(Month::load(&state, &month).totals().is_empty());
    drop(guard);
    meter.last -= Duration::from_secs(10);
    meter.bytes(1, 2);
    assert_eq!(Month::load(&state, &month).totals()["studio"].direct.sent_bytes, 33);
    drop(meter);
    let path = state.root.join(format!("ssh/traffic-{month}.json"));
    fs::write(&path, "damaged")?;
    drop(Meter::new(&state, "studio", "peer", false, 99, 200));
    assert_eq!(fs::read_to_string(&path)?, "damaged");
    assert!(Month::load(&state, &month).totals().is_empty());
    Ok(())
}
