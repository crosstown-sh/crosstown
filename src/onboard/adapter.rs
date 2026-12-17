//! Public, reviewable choices for installed job and machine adapters.
//! Only a member can change billing terms or the remote trust policy.
use super::{Hint, Table, Value};
use crate::{
    config::{Kind, Target},
    state::ci,
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value as Json, json};
use std::collections::BTreeMap;

pub(super) fn machine_fields() -> Vec<Json> {
    let mut fields = vec![
        json!({"key":"host_keys","label":"SSH host key authority","choices":["known-hosts","provider"],"default":"known-hosts"}),
        json!({"key":"watchdog","label":"Rental image watchdog","choices":["off","required"],"default":"off"}),
    ];
    for (key, label, placeholder, optional) in [
        ("watchdog_xtd", "xtd on the rented image", "/opt/crosstown/xtd", false),
        ("watchdog_socket", "Heartbeat socket on the image", "/var/lib/xt-watch/beat", false),
        ("lease_ttl", "Heartbeat timeout (optional)", "60s", true),
        ("uptime_max", "Maximum uptime (optional)", "Job limit", true),
    ] {
        fields.push(json!({"key":key,"label":label,"placeholder":placeholder,"optional":optional,
            "when":{"key":"watchdog","value":"required"}}));
    }
    fields.push(json!({"key":"warm","label":"Warm pool","choices":["off","one-slot"],"default":"off"}));
    fields.push(json!({"key":"warm_hours","label":"Warm hours in UTC (optional, defaults to all day)",
        "placeholder":"09:00-19:00","optional":true,"when":{"key":"warm","value":"one-slot"}}));
    for field in &mut fields {
        field["member_only"] = true.into();
    }
    fields
}

pub(super) fn rate(s: &str) -> Result<f64> {
    s.parse::<f64>()
        .ok()
        .filter(|n| n.is_finite() && *n > 0.0 && (*n * 525600.0).is_finite())
        .context(Hint("Use a positive number of included minutes per runner minute."))
}

pub(super) fn limits(values: &BTreeMap<String, String>, body: &mut Table, request: bool) -> Result<()> {
    let minutes = |k: &str| {
        values[k]
            .parse::<u32>()
            .ok()
            .filter(|n| (2..=525600).contains(n))
            .context(Hint("Enter whole minutes between 2 and 525600."))
    };
    let included = minutes("included_minutes")?;
    let limit = minutes("max_job_minutes")?;
    let rate = values.get("minute_rate").map(|s| rate(s)).transpose()?;
    let minimum = values
        .get("minimum_minutes")
        .map(|s| {
            s.parse::<u32>()
                .ok()
                .filter(|n| *n <= 525600)
                .context(Hint("Enter a whole minimum from 0 to 525600 minutes."))
        })
        .transpose()?;
    let maximum = ci::billable_units(u64::from(limit) * 60, minimum.unwrap_or_default(), rate.unwrap_or(1.0));
    // A member may still need to supply a fractional rate for a proposal.
    ensure!(
        request || maximum <= f64::from(included),
        Hint("The maximum reservation exceeds the included allowance. Check the rate, minimum and job limit.")
    );
    body.insert("included_minutes".into(), i64::from(included).into());
    body.insert("max_job_minutes".into(), i64::from(limit).into());
    if let Some(value) = rate {
        body.insert("minute_rate".into(), value.into());
    }
    if let Some(value) = minimum {
        body.insert("minimum_minutes".into(), i64::from(value).into());
    }
    Ok(())
}

pub(super) fn machine(values: &BTreeMap<String, String>, body: &mut Table, engine: &mut Table) -> Result<()> {
    if values["host_keys"] == "provider" {
        engine.insert("pinned_ssh".into(), true.into());
    }
    if values["watchdog"] == "required" {
        let mut watcher = Table::new();
        for key in ["xtd", "socket"] {
            let path = &values[&format!("watchdog_{key}")];
            ensure!(
                path.starts_with('/') && path[1..].split('/').all(|part| !matches!(part, "" | "." | "..")),
                Hint("Use absolute paths to the watchdog and its socket on the rented image.")
            );
            watcher.insert(key.into(), path.clone().into());
        }
        ensure!(watcher["xtd"] != watcher["socket"], Hint("Use separate paths for the watchdog and its socket."));
        engine.insert("watchdog".into(), Value::Table(watcher));
        for key in ["lease_ttl", "uptime_max"] {
            if let Some(value) = values.get(key) {
                let n = crate::duration::parse(value).map_err(|_| Hint("Enter a duration such as 60s or 10m."))?;
                if key == "lease_ttl" {
                    ensure!((6..=600).contains(&n), Hint("Use a heartbeat timeout from 6s to 10m."));
                } else {
                    ensure!(
                        n >= u64::from(values["max_job_minutes"].parse::<u32>()?) * 60,
                        Hint("The uptime limit must cover the maximum job duration.")
                    );
                }
                body.insert(key.into(), value.clone().into());
            }
        }
    }
    if values["warm"] == "one-slot" {
        body.insert("warm".into(), 1_i64.into());
        if let Some(hours) = values.get("warm_hours") {
            ensure!(
                crate::time::Hours::parse(hours).is_ok_and(|w| w.length >= 120),
                Hint("Use a UTC window like 09:00-19:00 lasting at least two minutes.")
            );
            body.insert("warm_hours".into(), hours.clone().into());
        }
    }
    Ok(())
}

pub(super) fn review(name: &str, t: &Target) -> Option<Json> {
    if !matches!(t.kind, Kind::External | Kind::Executor) {
        return None;
    }
    let limit = t.max_job_minutes?;
    let maximum = ci::Reservation::new(name, t).units(limit.checked_mul(60)?);
    let mut review = json!({"max_job_minutes":limit,"minute_rate":t.rate(),"minimum_minutes":t.minimum_minutes,
        "maximum_reservation":maximum,"included_minutes":t.included_minutes});
    if t.kind == Kind::External {
        let caps = t.connector().capabilities(t);
        let watchdog = caps.has("watchdog");
        review["machine"] = json!({"pinned_ssh":caps.has("pinned_ssh"),"watchdog":watchdog,
            "lease_ttl":if watchdog {Some(t.lease_ttl.as_deref().unwrap_or("60s"))} else {None},
            "uptime_max":t.uptime_max,"warm":t.warm,"warm_hours":t.warm_hours});
    }
    Some(review)
}

pub(super) fn print(review: &Json) {
    println!(
        "  Maximum reservation  {} included minutes · {} min limit · rate ×{} · {} min minimum",
        review["maximum_reservation"], review["max_job_minutes"], review["minute_rate"], review["minimum_minutes"]
    );
    if let Some(machine) = review.get("machine") {
        println!(
            "  SSH host keys  {}",
            if machine["pinned_ssh"] == true {
                "Authenticated provider, local SSH configuration ignored"
            } else {
                "Local known hosts or host CA"
            }
        );
        if machine["watchdog"] == true {
            println!(
                "  Watchdog required · timeout {} · uptime {}",
                machine["lease_ttl"].as_str().unwrap(),
                machine["uptime_max"].as_str().unwrap_or("reserved lifetime")
            );
        }
        println!("  Provider must enforce absolute expiry independently.");
        if machine["warm"].as_u64().unwrap_or(0) > 0 {
            println!(
                "  Warm pool · {} UTC · start explicitly with xt warm. Idle time uses minutes.",
                machine["warm_hours"].as_str().unwrap_or("all day")
            );
        }
    }
}
