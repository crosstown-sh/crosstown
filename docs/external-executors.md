# External command providers

Use `kind = "executor"` for a service that accepts a single command and returns files through its API. The adapter runs on the submitting computer and handles vendor authentication, upload, polling and cleanup. The remote job needs neither SSH nor xtd. For a service that hands out a host, see [external machines](external-machines.md). To use a [local container](containers.md), choose `kind = "container"` instead.

To supply the `STUDIO_AUTH` variable from the member’s keychain, use [provider sign-in](provider-login.md) with `token_env = "STUDIO_AUTH"`. The login is shared across targets with the same adapter configuration.

## Example

This example uses a fictional service. Install a trusted adapter at the configured path and give it access only to its own account. Its code runs with your local permissions. The [fixture](../tests/fake-executor.py) executes commands locally, so use it only with disposable test data.

```toml
[providers.studio]
tags = ["pool=west"]

[providers.studio.executor]
account = "demo"
protocol = ["/opt/studio/xt-adapter"]
env = ["STUDIO_AUTH"]
runtime = "container"
egress_control = true
dirty_tree = false

[targets.batch]
kind = "executor"
provider = "studio"
runtime = "container"
egress = ["packages.example"]
provider_secrets = ["PACKAGE_KEY"]
tags = ["render", "sdk=16.10"]
offer = { size = "full" }
fallback_offers = [{ size = "medium" }]
slots = 1
included_minutes = 100
max_job_minutes = 5
auto = false
```

```sh
xt targets --json
xt run -t batch --need pool=west --need 'sdk>=16.2' --ref HEAD --fetch out.txt -- 'printf hello >out.txt'
```

A single `[providers.studio]` can contain both `machine` and `executor` sections. Give all targets drawing from that provider the same `included_minutes` total. Each target sees the charges and outstanding reservations of the others. The shared tags describe the whole provider. Keep any machine-specific details on the individual targets.

Choose equivalent offers with the same tags, runtime and rate. The keys are arbitrary strings of letters, digits, dots, underscores and hyphens starting with a letter or digit. Each offer needs the same keys. Each alternative must be distinct. Only an explicit `available: false` advances to the next offer. A timeout, an ambiguous reply or a failed submission ends this attempt.

The runtime can be `host`, `vm` or `container`. Trust is always `third_party`. Logs arrive at completion. The adapter offers no terminal, reusable lease, ports, live streaming or keychain injection. Set `dirty_tree = true` only if the service may receive uncommitted files. Users must also opt in with `--dirty`. Offsite snapshot checks still apply. Review tracked files and any overlays before sending code to another organisation.

Each job reserves its maximum included minutes before dispatch. Crosstown allows one minute for provider steps within `max_job_minutes`. A shorter explicit timeout reserves the timeout rounded up to minutes plus that minute. The final charge uses the confirmed seconds rounded up to whole minutes, subject to `minimum_minutes` and `minute_rate`. This connector refuses paid dispatch even with `--paid always`. Provider-side limits and independent expiry must be in place before using an account with real resources.

## Provider secrets

An executor can supply secrets that already live in the provider's vault. The target owner names the variables the adapter may bind in `provider_secrets`. For example, the `batch` target above permits `PACKAGE_KEY`. To use it for a single job, request the name explicitly.

~~~sh
xt run -t batch --need cap:provider_secrets --secret PACKAGE_KEY --ref HEAD -- make dependencies
~~~

To supply it to every command on this target, add `secrets = ["PACKAGE_KEY"]` inside `[targets.batch]`. Only use defaults with workloads that should always have that access. An agent needs both the target and every selected name in its grant, including defaults. To request an extra name, specify the target directly. The capability selector also prevents an accidental switch to a local keychain target.

- Omit `provider_secrets` for an adapter without this protocol. No secret fields are sent. An empty list requests explicit confirmation that the provider binds no job secrets.
- List up to 32 distinct environment names. Defaults must be a subset. Keep the names separate from adapter credentials, `env` and `pass_env`. Shell control variables, `HOME`, `PWD`, `SHELL`, `TMPDIR` and Crosstown variables are reserved. Forwarding a matching caller variable with `--env` is refused.
- `xt targets --json` and the member console show the permitted names and defaults. Agent listings hide both lists. `xt doctor` checks availability of the configured names without starting a job. Review the code, provider permissions and who can see output before supplying a secret.

### Adapter requirements

1. For an opted-in run, `list` and `submit` carry `secret_names` at the top level. It is the sorted, deduplicated union of defaults and explicit requests. Even an empty selection is significant. Inventory and cleanup without a job request may omit this field.
2. Before receiving source, check that the authenticated account can bind exactly those names on the indicated offer and private destination. Confirm with `secrets_available: true` and echo the same `secret_names` array. Unknown support or altered names stop the attempt, including on an offer that reports itself full.
3. On submit, recheck the destination and arrange for the provider to resolve the names in the job. Supply the values to setup and the command only. Keep them out of source transfer, adapter messages, command arguments, cache keys, logs and receipts. Disable implicit job secrets. Refuse a job if the provider cannot enforce that selection and clean up when it ends.
4. Confirm the binding using `secrets_bound: true` and the same array in the submission acknowledgement. A missing or changed acknowledgement leaves the reservation pending. Job inspection, cancellation, release and output collection use the claim and never need the secret list again.

The signed record keeps the requested names in `provider.provider_secrets`. `provider.provider_secrets_confirmed` appears only when the adapter confirmed them on submission. Recovering a job ID cannot establish that. This records a trusted adapter's report. Malicious jobs can still disclose their own secrets. The [packaged test](../tests/standalone-executor.py) checks the protocol with synthetic values and an offline adapter.

## Outbound network policy

The provider's `runtime` describes what it runs. The target's optional `runtime` sets the minimum isolation. A VM satisfies a container minimum. The selector `--need runtime:container` still asks for that exact runtime. These checks do not create a container or VM.

Enable `egress_control = true` only on a trusted container or VM adapter that actually supports provider-side filtering. In the example, replace `packages.example` with the exact package host. The target's `egress` field has three settings.

| Target setting | Outbound access requested for the job |
| --- | --- |
| Omitted | Provider default. This target does not advertise `cap:egress_control`. |
| `egress = []` | Deny all outbound network access. Advertises both `cap:egress_control` and `cap:offline`. |
| `egress = ["packages.example"]` | Only the named hosts. Advertises `cap:egress_control`. |

Use up to 64 distinct lower-case DNS names with at least two labels. Wildcards, IP addresses, ports, URLs and trailing dots are refused. Each host is exact. Naming a domain does not allow all its subdomains. A host grant has no path or port restriction.

Use `xt targets --json` to review `minimum_runtime`, `capabilities.runtime` and `egress`. The host list is hidden from scoped agents in this report. With automatic placement use `--need cap:offline` to require a closed network on **every** candidate. A target policy only applies to that target. With a specific host list, name that target or restrict the group to targets with the same policy. `--need cap:egress_control` alone permits different lists.

### Adapter contract

1. For restricted jobs Crosstown sends the exact `egress` array at the top level of `list` and `submit`. Before packaging source it requires `egress_supported: true` and the same array in the same order from the authenticated inventory check. Verify support for the specific account, runtime, offer and destination. Even a full offer must confirm the policy before Crosstown tries another offer.
2. The trusted adapter must verify the destination and install the policy before allowing the workload to access any input, including checkout hooks or setup. It must keep the policy in force through teardown, independent of the client. Restrict the whole guest, including DNS, redirects and all interfaces. Refuse if the provider cannot enforce the exact list. Do not rely on a process environment variable or a client-side proxy alone.
3. Return `egress_enforced: true` and the exact array in the submission reply only after confirming enforcement. An uncertain reply keeps the reservation for recovery and never triggers another submission. The signed record stores the requested `provider.egress` and marks `provider.egress_confirmed` only for an acknowledged submission. Cleanup by claim works even when a future job's policy changes.

The list governs remote workload traffic. The adapter itself still needs access to its provider. A signed acknowledgement records what a trusted adapter reported. It cannot demonstrate actual isolation. The local fixture simulates these replies and runs commands without network isolation. Never use that fixture as a sandbox.

## Protocol v1

The [JSON Schema](executor-protocol.json) covers requests and replies. Each operation invokes the configured argument vector directly, from `/`. Standard input holds one JSON document. Return a single JSON reply on stdout and exit zero. The process gets a fixed system path, C locale and the named variables in `env`. Never include credentials in arguments, offers, response fields or job data. Crosstown suppresses adapter diagnostics and caps combined stdout and stderr at 1 MiB. Normal calls have at most 30 seconds and respect the run deadline. Final cleanup calls get up to 12 seconds each.

Every request includes `version`, `operation`, `account`, `runtime` and `offer`. Replies echo the version, operation and account with `ok: true`. Except for `list`, requests also carry a random `name`, the run ID as `lease`, a Unix timestamp in seconds as `expires_at` and the provider job `id`. Replies echo the name, lease and any known ID. Verify the account and resource binding against provider data on every call. Never use an unverified name to cancel or release a job.

| Operation | What the adapter must do |
|---|---|
| `list` | Return `jobs` with account, name, lease and immutable string ID per job. Return boolean `available` for this offer when alternatives are configured. |
| `submit` | Accept a single job with a null ID. Consume the input pack before replying. Bind the job to the account, name and lease, enforce expiry independently of the client, and return its ID and exact expiry. The provider must reject duplicate claims. |
| `inspect` | Return the state below. If the original reply was lost, use the claim to resolve a null ID. |
| `collect` | Write the exact archive named by `data.sha256` to the new local file `data.path` before replying. |
| `cancel` | Stop the identified running job. Leave its status available for inspection. |
| `release` | Dispose of the identified terminal job and its storage. Retain a final billing receipt for later inspection. |

`inspect` may return `pending` while the provider cannot establish ownership or final status. Return `running` or `cancelled` with the immutable ID once confirmed. Return `finished` with the ID, integer `exit` from 0 through 255 and lowercase `sha256` of the complete archive. A finished result must never change. Return `absent` with `seconds` only when there is authoritative evidence that no work or charges can follow. A temporary lookup failure or an empty inventory is insufficient. Seconds must fit the reservation. Zero is accepted only for an unconfirmed submission that never started.

## Destination privacy

A grouped request can [move to another provider](external-machines.md#when-a-whole-provider-is-full) before submission if every offer explicitly reports no capacity. Privacy or destination uncertainty stops the request.

Before offering capacity, the adapter must use the authenticated provider API to establish that the exact destination is private. Include `private: true` and a stable `destination` identifier in the `list` reply. Use a non-secret identifier of up to 253 characters in the same format as an offer key, excluding consecutive dots. If privacy cannot be verified, omit the evidence or return `private: false`. Crosstown refuses before packaging the snapshot. Inventory remains available for cleanup.

Crosstown pins the verified identifier in `submit.data.destination`. Recheck the same destination before uploading any bytes and refuse if it changed or became public. Confirm `private: true` and the same `destination` in the submission reply. A disagreement leaves the reservation unresolved. A trusted adapter must enforce this at upload time because a reply alone cannot prevent an incorrect upload.

## Source and output

`submit.data.pack` is an absolute path on the submitting computer. Upload its bytes and import them with `git index-pack --stdin` in a fresh repository with matching object format. Check out `data.commit` detached. It has no parents. The pack carries the selected tree including any tracked CI configuration. Never trigger repository automation on import.

Set `XT_ROOT` to the absolute checkout root. Run in `data.directory` relative to that root. Apply the shell fragment in `data.environment`, then optional `data.setup` and `data.command` in that order. Use a separate job environment with no adapter credentials. Setup failure must stop the command. Enforce `deadline_ms` in Unix milliseconds and tear down the entire process group by expiry, even if the client disconnects.

Return a ZIP with two plain files named `stdout` and `stderr` containing the raw streams, including empty streams. Store selected files under `files/` relative to the command directory. Use the union of `fetch`, `results.junit`, `results.defaults` and `results.artifacts[].pattern`, once per file. A literal fetch directory includes its descendants. Use relative paths without links, directory entries, traversal or `.git`. Crosstown checks the digest, paths, requested patterns, entry count (2,048) and size (256 MiB each for archive and expanded data) before emitting output. Fetched files never replace existing files. JUnit and artifacts use the same local processing as other jobs.

## Recovery

A lost submission reply leaves a reservation and never triggers another submission. Use `xt usage --json` to inspect pending work. Keep the original provider configuration available for recovery.

- `xt reconcile RUN` checks for final billing evidence without cancelling or releasing work.
- `xt sweep batch` can release a terminal job after its owner exits if its recorded ID matches fresh provider evidence. Active and unidentified jobs remain untouched.
- `xt cancel RUN` can recover an unknown ID by claim, save it, check it again and stop a running job. Cleanup requires an authoritative final inspection.

A lost release reply retains the known exit, slot and reservation until confirmed. Invalid output converts a successful command to exit 125 and preserves an existing nonzero command exit. No recovery path resubmits the workload.

Run `cargo test --locked --offline -j 1 --test executor` for the integration cases. After the [isolated release build](../CONTRIBUTING.md#release-build-and-browser-trials), run `python3 tests/standalone-executor.py --schema` with Ajv 8 available to Node. These tests use disposable jobs and synthetic credentials. Live account expiry and billing still need verification.
