//! Read models shared by the CLI, live console and offline demo.
use crate::{
    config::Config,
    ops,
    state::{RunMeta, State},
    time,
};
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs::OpenOptions,
    io::{BufReader, Read, Seek, SeekFrom},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

pub(super) const LOG_BYTES: u64 = 65536;

pub(super) fn file(path: &Path) -> Option<std::fs::File> {
    let f = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path).ok()?;
    f.metadata().ok()?.is_file().then_some(f)
}

fn record(state: &State, id: &str, name: &str) -> Option<Value> {
    let f = file(&state.run_dir(id).join(name))?;
    serde_json::from_reader(BufReader::new(f.take(512 * 1024))).ok()
}

fn row(state: &State, m: &RunMeta) -> Value {
    let placement = record(state, &m.id, "placement.json").unwrap_or_default();
    json!({
        "retry_of":m.retry_of, "retry_preempted":m.retry_preempted,
        "id":m.id,"lease":m.lease,"account":m.account,"review":crate::identity::approval::review(state,m),"shard":m.shard,"files":m.files,"no_source":m.no_source,"workspace":m.workspace,"command":m.command,"class":m.demand.class,
        "agent":m.demand.agent.is_some(),"principal":m.demand.principal,"target":m.target,"slot":m.slot,"state":m.state,"exit":m.exit,"failed":m.state.failed(m.exit),
        "created":m.created,"started":m.started,"ended":m.ended,
        "orphaned":m.is_live() && !state.owner_alive(&m.id),
        "pressure":record(state,&m.id,"pressure.json"),
        "summary":placement["summary"],"joined_to":placement["joined_to"],"shim_capture":m.shim_capture
    })
}

pub fn runs(state: &State, history: usize) -> Result<Vec<Value>> {
    Ok(rows(state, &ops::visible_runs(state)?, history))
}

fn rows(state: &State, runs: &[RunMeta], history: usize) -> Vec<Value> {
    let mut left = history;
    runs.iter()
        .rev()
        .filter(|m| {
            if m.is_live() {
                return true;
            }
            if left == 0 {
                return false;
            }
            left -= 1;
            true
        })
        .map(|m| row(state, m))
        .collect()
}

pub fn snapshot(state: &State, cfg: &Config) -> Result<Value> {
    let now = time::now_s();
    let month = time::month(now);
    let mut usage = BTreeMap::new();
    for e in state.ledger(&month)? {
        let unit = if e.provider == "own" {
            "own"
        } else if e.core_seconds.is_some() {
            "cost"
        } else {
            "minutes"
        };
        let entry = usage.entry((e.target, e.provider, unit)).or_insert((0u64, 0u64, 0f64));
        if !e.warm_pool {
            entry.0 += 1;
            entry.1 = entry.1.saturating_add(e.seconds);
        }
        entry.2 += e.billed_minutes;
    }
    let usage=usage.into_iter().map(|((target,provider,unit),(count,seconds,billed))|
        json!({"target": target,"provider":provider,"runs":count,"seconds":seconds,"unit":unit,"billed":billed})
    ).collect::<Vec<_>>();
    let leases = crate::lease::active(state)?.iter().map(|l| l.summary()).collect::<Vec<_>>();
    let history = ops::visible_runs(state)?;
    let mut snapshot = json!({"version":1,"leases":leases,"demo":false,"at":now,"month":month,"usage":usage,
        "targets":ops::target_report(cfg,state,&history)?,"runs":rows(state,&history,100)});
    // Both panels must use the same verified revision. If verification fails,
    // keep queue diagnostics visible without presenting unverified limits.
    match crate::identity::Authority::open(state) {
        Ok(auth) => {
            snapshot["roster"] = auth.device_status();
            // Only the member console compares configured worker keys against
            // this revision. Never publish pins on an unverifiable roster.
            if snapshot["roster"]["status"] == "trusted"
                && let Some(rows) = snapshot["targets"].as_array_mut()
            {
                for row in rows {
                    if let Some(device) =
                        row["name"].as_str().and_then(|n| cfg.targets.get(n)).and_then(|t| t.worker_device.as_ref())
                    {
                        row["worker_device"] = json!(device);
                    }
                }
            }
            snapshot["spending"] = serde_json::to_value(state.current_report(cfg, &month, &auth)?)?;
        }
        Err(_) => snapshot["roster"] = json!({"status":"invalid"}),
    }
    Ok(snapshot)
}

pub fn detail(state: &State, id: &str) -> Result<Value> {
    ensure!(!state.run_dir(id).is_symlink(), "invalid run directory");
    let m = state.read_meta(id)?;
    let mut log = None;
    let mut truncated = false;
    if let Some(mut f) = file(&state.log_path(id)) {
        let size = f.metadata()?.len();
        truncated = size > LOG_BYTES;
        f.seek(SeekFrom::Start(size.saturating_sub(LOG_BYTES)))?;
        let mut buf = Vec::new();
        f.take(LOG_BYTES).read_to_end(&mut buf)?;
        log = Some(String::from_utf8_lossy(&buf).into_owned());
    }
    let (results, signature) = match crate::identity::record::report(state, id) {
        Ok(Some(pair)) => pair,
        Ok(None) => (record(state, id, "results.json").unwrap_or_default()["report"].clone(), Value::Null),
        Err(_) => (Value::Null, json!({"mode":"invalid"})),
    };
    Ok(
        json!({"version":1,"run":row(state,&m),"results":results,"signature":signature,"placement":record(state,id,"placement.json"),
              "usage":record(state,id,"usage.json"),"log":log,"truncated":truncated}),
    )
}

pub fn demo() -> Value {
    static START: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let now = time::now_s();
    let started = *START.get_or_init(|| now);
    let rows = [
        ("cargo test --workspace", "running", "orchard", "here", "here (warm checkout)", 41),
        ("pnpm test", "running", "storefront", "box", "box (available slot)", 64),
        ("cargo check --all-targets", "queued", "orchard", "", "here needs 4 GiB free", 17),
        ("swift test", "queued", "atlas", "", "here has no free slot", 9),
        ("npm run typecheck", "done", "storefront", "here", "here (available slot)", 190),
        ("cargo test --lib", "done", "orchard", "box", "box (warm checkout)", 264),
    ];
    let runs=rows.iter().enumerate().map(|(i,(command,status,workspace,target,summary,age))|{
        let start=started-age;
        let principal = match i {
            0 | 2 => Some(json!({"name":"builder","key":"11".repeat(32),"issuer":"bb".repeat(32)})),
            1 | 4 => Some(json!({"name":"frontend","key":"22".repeat(32),"issuer":"bb".repeat(32)})),
            _ => None,
        };
        json!({"id":format!("demo-{i}"),"lease":(i==0).then_some("l-demo"),"workspace":workspace,"command":command,"class":if matches!(i,2|4){"check"}else{"test"},
            "agent":i!=3,"principal":principal,"target":(!target.is_empty()).then_some(target),"slot":(!target.is_empty()).then_some(1),
            "state":status,"exit":(*status=="done").then_some(i32::from(i==5)),"failed":i==5,
            "created":start,"started":(*status!="queued").then_some(start),
            "ended":(*status=="done").then_some(start+75),"orphaned":false,"pressure":null,
            "summary":summary,"joined_to":null})
    }).collect::<Vec<_>>();
    let mut targets=[("here","local","macos",1,2),("box","ssh","linux",3,12)].map(|(name,kind,os,slots,free)|json!({
        "name":name,"kind":kind,"catalog":kind,"auto":true,"slots":slots,"free_slots":(2..=slots).collect::<Vec<_>>(),
        "arch":"arm64","os":os,"hold":null,"provider":"studio","provider_tags":["pool=studio"],
        "target_tags":[if kind=="local"{"interactive"}else{"render"}],
        "tags":["pool=studio",if kind=="local"{"interactive"}else{"render"},"arch:arm64",format!("os:{os}"),format!("kind:{kind}")],
        "observed_tags":["git=2.48.1","node=22.16.0","rust=1.87.0"],
        "capabilities":{"delivery":if kind=="local"{"in_place"}else{"worker"},"runtime":"host","trust":"own","features":["exec","probe","software"]},
        "software":{"received":now-12, "inventory":{"sampled_at":now-12,"os_version":if os=="macos"{"15.6"}else{"24.04"},
            "tools":{"git":"2.48.1","node":"22.16.0","rust":"1.87.0"},"xcode_versions":[],"simulator_runtimes":[],"gpus":[]}},
        "reading":{"sampled_at":now,"cpus":8,"free_memory_bytes":(free as u64)<<30,"total_memory_bytes":16u64<<30}
    }));
    targets[1]["worker_device"] = json!("cc".repeat(32));
    targets[1]["capabilities"]["features"] = json!(["exec", "probe", "software", "worker_queue", "signed_worker"]);
    targets[1]["reading"]["worker_queue"] = json!({"waiting":0,"offered":[],"roster_revision":"7"});
    json!({"version":1,"demo":true,"at":now,
        "roster":{"status":"trusted","revision":"7","admin":"aa".repeat(32),"device":"bb".repeat(32),
                  "devices":["bb".repeat(32),"cc".repeat(32)]},"month":time::month(now),"runs":runs,"targets":targets,
        "leases":[{"id":"l-demo","principal":runs[0]["principal"],"target":"here","slot":1,"workspace":"orchard","session":null,"run":"demo-0","state":"busy","deadline":now+2400}],
        "usage":[{"target":"here","provider":"own","seconds":15742,"runs":122,"unit":"own","billed":0},
                 {"target":"box","provider":"own","seconds":9085,"runs":69,"unit":"own","billed":0}]})
}

pub fn example(id: &str) -> Option<Value> {
    let sample = demo();
    let row = sample["runs"].as_array()?.iter().find(|r| r["id"] == id)?;
    let log = match id {
        "demo-0" => Some("Compiling orchard v0.2.1\nRunning 216 tests\n"),
        "demo-1" => Some("Running storefront tests\n"),
        "demo-4" => Some("Type check passed\n"),
        "demo-5" => Some("test cart::total ... FAILED\n"),
        _ => None,
    };
    let results = (id == "demo-5").then(|| {
        json!({
            "version":1,"run":id,"command_exit":1,"artifacts":[],"errors":[],
            "summary":{"tests":48,"failures":1,"errors":0,"skipped":2,"failed":[
                {"suite":"cart","name":"total","kind":"failure","message":"Expected 42.00, got 41.99"}
            ]}
        })
    });
    Some(
        json!({"version":1,"run":row,"results":results,"signature":null,"placement":{"summary":row["summary"],"decision":{"target":row["target"]}},
                "usage":null,"log":log,"truncated":false}),
    )
}
