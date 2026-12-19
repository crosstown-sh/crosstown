# Running work through Crosstown

Start with `xt --help` on the machine running the job. Check `xt targets --json` for destinations visible to this caller. A name in a grant can be unavailable in today's configuration. A configured tag describes an environment. Use a measured requirement such as `--need tool:node@22` when a version matters.

## Request a connection

Browse `xt connections --json` or call `xt_connections` with an optional `search`. For a requested new service, use `xt connect SERVICE --request` or `xt_connect` with the service ID and non-secret `set` entries. Omit fields marked `member_only`. A member reviews the proposal in [Connections](connections.md). A pending request grants no access. Read `targets[].slots` and `targets[].auto` for the configured limit and automatic placement setting. You can propose `slots=3`. A member chooses [placement and local working hours](connections.md#choose-slots-and-placement). Check `xt targets --json` before attempting a job.

Read `target_tags` and `provider_tags` on visible targets in `xt_connections`. Propose confirmed labels using a single entry such as `tags=render,sdk=16.10`. When editing, supply the complete replacement list of custom tags and leave preset tags to the runner profile. Put version comparisons in job requirements. A tag is a placement claim and cannot grant access.

For a runner, inspect `profiles` on the `runs_on` field of the chosen service. Propose an exact label and optionally `auth=github-app` for a private project. The member supplies the App identity, rate and allowance. Keep keys out of requests.

For adapter fields with `format` set to `offers`, use one `set` entry such as `offer=size=large,region=west|size=large,region=east`. Only propose equivalent choices in approved regions with the same capabilities and billing terms. Leave [billing rates, minimums, SSH trust, watchdog and warm pool settings](connections.md#review-limits-and-machine-settings) to a member. If a submission or machine request has an uncertain outcome, leave recovery on the original offer.

For SSH, leave `host` and its `detected_by` platform field to the member if unknown. For example, `xt connect tailscale --set work_dir=/srv/xt --request` requests a machine without opening a connection. When `discover.provider` appears on the host field, the member can select a running machine from their provider CLI. Leave the host and platform out of the proposal for that flow. Do not guess a platform or run member discovery.

For a visible target, ask for a member check with `xt_check_connection` or `xt check-connection NAME --request`. Read `targets[].last_check` via `xt_connections` and verify the timestamp. Use `last_check.issue` and `last_check.hint` to explain a failure. For `workflow_changed`, direct the member to compare `xt setup github` with the selected workflow before changing it. For adapters, `last_check.offer_available` reports capacity at that time in preference order. A null entry means unreported. A successful test can still show all offers full. It grants no access and reserves no capacity.

For a second target on the same provider, check `targets[].reuse.fields` in `xt_connections`. Propose only those overrides with `xt_reuse_connection` or `xt reuse-connection SOURCE NEW --set KEY=VALUE --request`. The new target shares usage and credentials. It needs a separate grant after a member saves it.

When asked to change a visible catalogue target, propose only the changed fields with `xt_edit_connection` or `xt edit-connection NAME --set KEY=VALUE --request`. Request removal with `xt_disconnect` or `xt disconnect NAME --request`. A member must review and apply changes. Leave credentials, grants and member-only fields to the member. A pending request keeps the existing destination in use.

## Before dispatch

* Keep the assigned identity, config and state directory. A rejected grant needs the operator's attention. Removing the credential can give a process member access. Keep keys and console links out of command arguments and logs.
* With PATH shims, run the usual command once. Use `xt classify cargo test` to inspect an example. For work that changes the tree, set `XT_NO_MOVE=1`. For side effects that must occur once per invocation, set `XT_NO_MERGE=1`. Signed agents cannot join another caller's output stream.
* For explicit placement, check the destination, data policy and budget. One argument after `--` is a shell line. Separate arguments preserve the argument list. SSH can receive uncommitted changes. CI normally uses committed source. Only forward approved files and named secrets to trusted code.
* Use `--no-source` for diagnostics that only need the machine's installed tools. A worker keeps those files separate from source checkouts. Other callers on the same slot can see what you leave behind. An `exec` on such a lease cannot use `--sync`.
* A named target can permit payment by default. Use `--paid never` to exclude paid overages or `--paid ask` to request a decision. A grant's limit, charged usage and open reservations concern that key alone. Member, team and provider limits still apply. A grant cannot approve its own pending charge.
* Use `xt lease --foreground` only if you can keep the process running and read the first output line. A lost heartbeat cancels active work. Use plain `xt lease` for command substitution. Leave `xt watch` slots to their watcher.
* Use one command at a time on a lease. Local edits are visible immediately. On SSH, `xt exec --sync` can replace changes on the worker. Use `xt leases --json` to check ownership and state. Release your own finished lease by ID. Releasing a busy lease cancels its work. A target name can lift a hold.

## When a run stalls or stops

Save the run ID. Use `xt ps --all --json` for state and `xt logs --placement RUN` for the last placement decision. Check the diagnostic and the run together. A command can return the same number as the client.

While a spending request is pending, call `xt_logs` with `{"run":"RUN_ID","placement":true}`. Report `proposal.target`, the relevant `candidates` and their reasons, and the maximum from `approval`. A proposal holds no slot. Once a member answers, check the same run again for the actual `decision.target` and current state. The scheduler may find free capacity by then.

| Observation | What to check next |
|---|---|
| Waiting for capacity or approval | Check placement and the existing request. Let the operator decide any pending spend. A slot wait is separate from the command timeout. |
| Replaced while queued (75) | Find the newer request in the queue before scheduling more work. |
| Timed out (124) or cancelled (130) | Inspect the original run and any remaining lease. Cleanup can continue after the client returns. |
| Refused or incomplete (125) | Check whether the command actually started. A failed artifact transfer or report collection can follow successful execution. Use `xt results RUN --json` and inspect `report.command_exit` and `report.errors` when a report exists. A run recorded as `unreachable` ran to the end on the provider, but its results couldn't be fetched. Read its log there before running it again. |
| Lost connection, missing receipt or orphaned run | Inspect the original ID and ask the operator to reconcile uncertain cleanup. Never replay a command whose outcome remains unknown. |

If you don’t know the run ID, read the ends of recent failures with `xt logs --recent 3 --failed -n 40 --json` or call `xt_logs` with `{"recent":3,"failed":true,"tail":40,"json":true}`. The filter uses recorded outcomes. A job without saved output still counts toward the run limit. Consult `xt ps --all --json` and the placement record for refusals or missing logs.

For explicit runs, start with `xt logs RUN -n 80`. Find failures with `xt logs RUN --search failed -i -C 2 --limit 4 --json`. Use `--recent 10` in place of the ID to search recent visible runs. To compare failures on one machine, add `--target studio --first-per-run` or call `xt_logs` with `{"recent":10,"target":"studio","search":"failed","ignore_case":true,"first_per_run":true,"json":true}`. Substitute the actual target. An optional `workspace` narrows the search before the run count applies. Resume a single run with `--from` and its last complete JSON line’s `next` byte offset. Shims leave command output on the caller’s streams. If the owner enabled piped output capture, use the same log commands for intercepted jobs. A joined run returns the original execution’s log and ID. Keep the returned ID with the byte offset. A signed record covers what the client recorded. It cannot prove an untrusted worker executed honestly. Keep diagnostic output private.

## Limits of this account

A grant limits Crosstown operations. Local code still has the OS account's permissions. Sandbox rules may prevent access to the admission socket. Preserve those rules and report the refusal. Without delegated Linux cgroup containment, a child that leaves the supervised process group can survive cancellation. A stopped client alone cannot prove a remote resource was released.
