//! One allowlist defines both the advertised schemas and the argv we can
//! construct. No free-form CLI flags, config overrides or approval tools.
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

struct Tool {
    name: &'static str,
    description: &'static str,
    required: &'static [&'static str],
    optional: &'static [&'static str],
    fixed: &'static [&'static str],
}

const TOOLS: &[Tool] = &[
    Tool {
        name: "connections",
        description: "Browse service IDs, fields and visible targets including slot counts and automatic placement. reuse.fields lists overrides for xt_reuse_connection. For eligible workers, overflow shows the configured command classes before live checks. No provider calls.",
        required: &[],
        optional: &["search"],
        fixed: &["--json"],
    },
    Tool {
        name: "reuse_connection",
        description: "Propose a new target using a visible catalogue target's existing provider and allowance. Use name for the new target and set for non-secret target settings like repo, runs_on or offer. Only a member can save. Does not grant access.",
        required: &["target", "name"],
        optional: &["set"],
        fixed: &["--json", "--request"],
    },
    Tool {
        name: "edit_connection",
        description: "Propose changes to one visible catalogue connection. Supply non-secret KEY=VALUE strings. Omit member-only fields. Only a member can apply the change.",
        required: &["target", "set"],
        optional: &[],
        fixed: &["--json", "--request"],
    },
    Tool {
        name: "disconnect",
        description: "Ask a member to disconnect a visible catalogue target. Changes no configuration, grants or resources.",
        required: &["target"],
        optional: &[],
        fixed: &["--json", "--request"],
    },
    Tool {
        name: "check_connection",
        description: "Ask a member to test a visible target. No credentials or network calls. Poll xt_connections for the latest check.",
        required: &["target"],
        optional: &[],
        fixed: &["--json", "--request"],
    },
    Tool {
        name: "connect",
        description: "Propose one connection for member review in Connections. Use non-secret KEY=VALUE strings from xt_connections in set. For fields with format offers, separate public key=value pairs with commas and equivalent fallback offers with | in preference order. Omit member_only fields. Leave discoverable destinations and fields with detected_by blank for the member to choose or detect. Replaces your previous request. Never include tokens or keys.",
        required: &["service"],
        optional: &["name", "set"],
        fixed: &["--json", "--request"],
    },
    Tool {
        name: "rules",
        description: "Read execution rules, failure recovery and this caller's agent budget and reservations.",
        required: &[],
        optional: &[],
        fixed: &["--json"],
    },
    Tool {
        name: "targets",
        description: "Find available targets and their capabilities.",
        required: &[],
        optional: &[],
        fixed: &["--json"],
    },
    Tool {
        name: "run",
        description: "Queue and execute one command, waiting for any required approval. Use an argument array. One element is a shell line.",
        required: &["command"],
        optional: &[
            "target",
            "need",
            "files",
            "retry_preempted",
            "no_source",
            "dirty",
            "timeout",
            "workspace",
            "paid",
            "junit",
            "artifact",
            "secret",
            "fail_on_test_failures",
            "shard",
        ],
        fixed: &[],
    },
    Tool {
        name: "lease",
        description: "Reserve a slot for repeated commands. Returns its lease ID.",
        required: &[],
        optional: &["target", "need", "workspace", "no_source", "ttl", "idle"],
        fixed: &[],
    },
    Tool {
        name: "exec",
        description: "Execute a command in an existing lease. Use sync to refresh a worker checkout.",
        required: &["lease", "command"],
        optional: &["sync", "timeout", "junit", "artifact", "secret", "fail_on_test_failures"],
        fixed: &[],
    },
    Tool {
        name: "release",
        description: "Release an owned lease or detached session.",
        required: &["lease"],
        optional: &[],
        fixed: &[],
    },
    Tool {
        name: "leases",
        description: "List reservations visible to this principal.",
        required: &[],
        optional: &["all"],
        fixed: &["--json"],
    },
    Tool {
        name: "session",
        description: "Start a detached terminal and return its lease ID. Use xt attach from an interactive terminal.",
        required: &["command"],
        optional: &["name", "target", "need", "workspace", "no_source", "ttl", "port", "share"],
        fixed: &["--detach"],
    },
    Tool {
        name: "sessions",
        description: "List this principal's terminals. Specify target for live accessible sessions on one direct worker. Omit all when specifying target.",
        required: &[],
        optional: &["all", "target"],
        fixed: &["--json"],
    },
    Tool {
        name: "ps",
        description: "List queued and running commands. Include history with all.",
        required: &[],
        optional: &["all"],
        fixed: &["--json"],
    },
    Tool {
        name: "logs",
        description: "Read saved output or placement by run ID. For debugging use search and context, or tail. Use recent with search or tail across visible runs. Set failed to select failures before counting. JSON Lines includes next for resuming.",
        required: &[],
        optional: &[
            "run",
            "placement",
            "tail",
            "from",
            "search",
            "ignore_case",
            "context",
            "limit",
            "recent",
            "target",
            "workspace",
            "failed",
            "first_per_run",
            "json",
        ],
        fixed: &[],
    },
    Tool {
        name: "cancel",
        description: "Cancel a run, shard or group by ID.",
        required: &["run"],
        optional: &[],
        fixed: &[],
    },
    Tool {
        name: "results",
        description: "Read a test report, shard IDs and artifact manifest.",
        required: &["run"],
        optional: &[],
        fixed: &["--json"],
    },
    Tool {
        name: "record",
        description: "Read a completed run's signed record.",
        required: &["run"],
        optional: &[],
        fixed: &[],
    },
    Tool {
        name: "artifact",
        description: "Verify a named artifact and locate the files.",
        required: &["run", "name"],
        optional: &[],
        fixed: &["--json"],
    },
];

enum Field {
    Flag,
    List,
    Count,
    LogNumber(u64, u64),
    Text,
}
fn field(key: &str) -> Field {
    match key {
        "all" | "retry_preempted" | "no_source" | "dirty" | "sync" | "placement" | "fail_on_test_failures" => {
            Field::Flag
        }
        "set" | "command" | "files" | "need" | "junit" | "artifact" | "secret" | "port" | "share" => Field::List,
        "shard" => Field::Count,
        "tail" | "from" => Field::LogNumber(0, 9_007_199_254_740_991),
        "limit" => Field::LogNumber(1, 9_007_199_254_740_991),
        "context" => Field::LogNumber(0, 100),
        "recent" => Field::LogNumber(1, 1000),
        "json" | "ignore_case" | "first_per_run" | "failed" => Field::Flag,
        _ => Field::Text,
    }
}

pub fn list() -> Value {
    let tools = TOOLS
        .iter()
        .map(|t| {
            let mut properties = json!({});
            for &name in t.required.iter().chain(t.optional) {
                properties[name] = match field(name) {
                    Field::Flag => json!({"type":"boolean"}),
                    Field::LogNumber(min,max) => json!({"type":"integer","minimum":min,"maximum":max}),
                    Field::Count => json!({"type":"integer","minimum":2,"maximum":64}),
                    Field::Text => json!({"type":"string","minLength":1}),
                    Field::List => json!({"type":"array","minItems":1,"maxItems":512,"items":{"type":"string"}}),
                };
                let hint = match name {
                    "from" => "Resume at a byte offset from next. Incompatible with recent or tail.",
                    "tail" => "Read only the last N lines before filtering.",
                    "limit" => "Maximum total matches, or lines without a search.",
                    "search" if t.name == "connections" => "Filter by service name, identifier, category or route.",
                    "search" => "Literal substring, one line. Use ignore_case for ASCII case folding.",
                    "context" => "Surround each match with this many lines.",
                    "recent" => "Search or tail the last N visible runs after filtering, newest first.",
                    "failed" => "With recent, select nonzero exits, failures, timeouts, refusals and unavailable workers.",
                    "target" if t.name == "logs" => "With recent, only runs assigned to this exact target.",
                    "workspace" if t.name == "logs" => "With recent, only this exact workspace.",
                    "first_per_run" => "With recent, show the first matching line per distinct log and any requested context.",
                    "json" => "Return JSON Lines with run, offset, next, matched, text and truncated.",
                    "share" => {
                        properties[name]["maxItems"] = 32.into();
                        properties[name]["uniqueItems"] = true.into();
                        properties[name]["items"]["pattern"] = "^[0-9a-f]{64}$".into();
                        "Paired device public keys allowed to read and type. Requires cap:shared_sessions and worker access. Omit for a private session."
                    }
                    "port" => {
                        properties[name]["items"]["pattern"] = "^[0-9]+(:[0-9]+)?$".into();
                        "Loopback TCP forwards, each LOCAL or LOCAL:REMOTE, e.g. 8080:3000. Requires cap:ports."
                    }
                    "secret" => {
                        properties[name]["maxItems"]=32.into();
                        properties[name]["items"]=json!({"type":"string","maxLength":128,"pattern":"^[a-zA-Z_][a-zA-Z0-9_]*$"});
                        "Secret names only. Use an explicit target with cap:provider_secrets for provider-held values."
                    },
                    "no_source" => "Use the local directory or a persistent worker directory. No source transfer. Incompatible with files or project-tools.",
                    "files" => "Use only these relative paths, directories or globs in a temporary copy. No repository required. Git ignore rules do not apply.",
                    "dirty" => "Allow the selected files on a provider. Requires files.",
                    "artifact" => "NAME=GLOB declarations relative to the command directory.",
                    "paid" => "never, ask, always, or after a duration such as after 5m",
                    "retry_preempted" => "Only with explicit consent for a repeatable command. Retry once on another matching offline VM after confirmed owner handback. Incompatible with shard.",
                    "shard" => "Partition count. Include {shard} and {shards} in the command.",
                    "ttl" | "idle" | "timeout" => "Duration such as 30s, 10m or 2h.",
                    _ => continue,
                };
                properties[name]["description"] = hint.into();
            }
            let mut schema=json!({"type":"object","properties":properties,"required":t.required,"additionalProperties":false});
            if t.name=="logs" {
                schema["oneOf"]=json!([{"required":["run"]},{"required":["recent"]}]);
                schema["allOf"]=json!([{"if":{"required":["recent"]},"then":{"anyOf":[{"required":["search"]},{"required":["tail"]}]}}]);
                schema["dependentRequired"]=json!({"context":["search"],"ignore_case":["search"],"target":["recent"],"workspace":["recent"],"failed":["recent"],"first_per_run":["recent","search"]});
            }
            if t.name=="run" {
                schema["dependentRequired"]=json!({"dirty":["files"]});
                schema["allOf"]=json!([{"not":{"required":["retry_preempted","shard"],"properties":{"retry_preempted":{"const":true}}}}]);
                schema["not"]=json!({"required":["files","no_source"],"properties":{"no_source":{"const":true}}});
            }
            json!({"name":format!("xt_{}",t.name),"description":t.description,"inputSchema":schema})
        })
        .collect::<Vec<_>>();
    json!({"tools":tools})
}

fn string(v: &Value) -> Result<&str> {
    v.as_str().filter(|s| !s.contains('\0')).context("expected a string without NUL")
}

pub fn arguments(params: &Value) -> Result<Vec<String>> {
    let name = params["name"].as_str().and_then(|n| n.strip_prefix("xt_")).context("unknown tool")?;
    let t = TOOLS.iter().find(|t| t.name == name).context("unknown tool")?;
    let empty = json!({});
    let input = params.get("arguments").unwrap_or(&empty).as_object().context("expected an arguments object")?;
    ensure!(
        input.keys().all(|k| t.required.contains(&k.as_str()) || t.optional.contains(&k.as_str())),
        "unknown argument"
    );
    ensure!(
        name != "sessions" || !input.contains_key("target") || input.get("all") != Some(&Value::Bool(true)),
        "remote sessions are live only"
    );
    ensure!(!input.contains_key("dirty") || input.contains_key("files"), "dirty requires files");
    if input.get("no_source") == Some(&Value::Bool(true)) {
        ensure!(!input.contains_key("files"), "no_source cannot be combined with files");
        ensure!(
            !input.get("need").and_then(Value::as_array).is_some_and(|n| n.iter().any(|s| s == "project-tools")),
            "project-tools requires source"
        );
    }
    ensure!(
        input.get("retry_preempted") != Some(&Value::Bool(true)) || !input.contains_key("shard"),
        "retry_preempted cannot be combined with shard"
    );
    if name == "logs" {
        let has = |key: &str| input.contains_key(key);
        ensure!(has("run") != has("recent"), "provide either run or recent");
        ensure!(
            has("recent") || !(has("target") || has("workspace") || has("first_per_run") || has("failed")),
            "recent required"
        );
        ensure!(!has("recent") || has("search") || has("tail"), "recent requires search or tail");
        ensure!(has("search") || !(has("first_per_run") || has("context") || has("ignore_case")), "search required");
        ensure!(!has("from") || !(has("recent") || has("tail")), "invalid cursor");
        if let Some(v) = input.get("search") {
            let s = string(v)?;
            ensure!(!s.contains('\n') && s.len() <= 4096, "invalid search");
        }
        if input.get("placement") == Some(&Value::Bool(true)) {
            ensure!(
                input.keys().all(|k| matches!(k.as_str(), "run" | "placement")),
                "placement is separate from log filters"
            );
        }
    }
    let mut args = vec![name.replace('_', "-")];
    args.extend(t.fixed.iter().map(|s| s.to_string()));
    let mut command = vec![];
    for &key in t.required.iter().chain(t.optional) {
        let Some(v) = input.get(key) else {
            ensure!(!t.required.contains(&key), "missing {key}");
            continue;
        };
        let flag = format!("--{}", key.replace('_', "-"));
        match field(key) {
            Field::Text => {
                let s = string(v)?;
                ensure!(!s.is_empty(), "empty {key}");
                if t.required.contains(&key) || key == "run" {
                    ensure!(crate::config::valid_name(s) && !s.starts_with('-'), "invalid {key}");
                    if key == "lease" {
                        ensure!(crate::lease::is_id(s), "invalid lease ID");
                    }
                    args.push(s.into());
                } else {
                    args.push(format!("{flag}={s}"));
                }
            }
            Field::Flag => {
                if v.as_bool().context("expected boolean")? {
                    args.push(flag);
                }
            }
            Field::LogNumber(min, max) => {
                let n = v.as_u64().filter(|n| (min..=max).contains(n)).context("invalid log parameter")?;
                args.push(format!("{flag}={n}"));
            }
            Field::Count => {
                let n = v.as_u64().filter(|n| (2..=64).contains(n)).context("invalid shard count")?;
                args.push(format!("{flag}={n}"));
            }
            Field::List => {
                let items = v
                    .as_array()
                    .filter(|a| (1..=512).contains(&a.len()))
                    .context("expected a nonempty list of up to 512 strings")?;
                if key == "secret" {
                    ensure!(items.len() <= 32, "too many secrets");
                }
                if key == "share" {
                    ensure!(items.len() <= 32, "at most 32 shared devices");
                    let mut devices = std::collections::BTreeSet::new();
                    for item in items {
                        let id = string(item)?;
                        crate::identity::verifying_key(id)?;
                        ensure!(devices.insert(id), "duplicate shared device");
                    }
                }
                let mut ports = std::collections::BTreeSet::new();
                for item in items {
                    let s = string(item)?;
                    if key == "secret" {
                        ensure!(crate::secrets::valid(s), "expected a secret name, never a value");
                    }
                    if key == "files" {
                        let path = s.strip_prefix("./").unwrap_or(s);
                        crate::results::paths::Pattern::new(path.strip_suffix('/').unwrap_or(path))?;
                    }
                    if key == "port" {
                        ensure!(s.bytes().all(|b| b.is_ascii_digit() || b == b':'), "expected LOCAL or LOCAL:REMOTE");
                        let mapping = s.parse::<crate::lease::Forward>()?;
                        ensure!(ports.insert(mapping.local), "duplicate local port");
                    }
                    if key == "command" {
                        command.push(s.to_owned());
                    } else {
                        args.push(format!("{flag}={s}"));
                    }
                }
            }
        }
    }
    if !command.is_empty() {
        args.push("--".into());
        args.extend(command);
    }
    Ok(args)
}
