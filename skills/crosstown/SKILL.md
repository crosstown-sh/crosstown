---
name: crosstown
description: Run or inspect builds and tests through Crosstown (xt) when the user or project uses its queue, target selection, leases or PATH shims. Diagnose placement and recover the outcome of an interrupted run.
---

# Crosstown

Read `xt --help` and the relevant subcommand's `--help` from the installed client. A machine may have an older version. When available, use `xt rules --json` or the MCP tool `xt_rules` to read this caller's grant limits and recovery guide. Keep the supplied `XT_CONFIG`, `XT_STATE_DIR` and identity. Never print `XT_KEY` or clear it to escape a refusal.

## Suggest a connection

Use `xt connections --json` or `xt_connections` to discover services. When asked to suggest a target, use `xt connect SERVICE --request` or `xt_connect` with an array of non-secret `key=value` strings in `set`. Read `targets[].slots` and `targets[].auto` for the configured limit and placement. You can propose a slot count. Leave `member_only` fields, including automatic placement and local availability, to the member. A proposal replaces your previous one and expires in an hour. Verify access separately with `xt targets --json`.

For a GitHub runner, check `profiles` on the `runs_on` field. Propose an exact label and optionally `auth=github-app` for a private project. Leave App identity, rate and allowance to the member.

For SSH, leave `host` and its `detected_by` platform field to the member if unknown. For example, `xt connect tailscale --set work_dir=/srv/xt --request` requests a machine without opening a connection. Do not guess a platform or run member discovery.

For a visible target, ask for a member check with `xt_check_connection` or `xt check-connection NAME --request`. Read `targets[].last_check` via `xt_connections` and verify the timestamp. Use `last_check.issue` and `last_check.hint` to explain a failure. For `workflow_changed`, suggest comparing the file with `xt setup github` before changing it. A successful test does not grant access.

For a second target on the same provider, check `targets[].reuse.fields` in `xt_connections`. Propose only those overrides with `xt_reuse_connection` or `xt reuse-connection SOURCE NEW --set KEY=VALUE --request`. The new target shares usage and credentials. It needs a separate grant after a member saves it.

When asked to change a visible catalogue target, propose only the changed fields with `xt_edit_connection` or `xt edit-connection NAME --set KEY=VALUE --request`. Request removal with `xt_disconnect` or `xt disconnect NAME --request`. A member must review and apply changes. Leave credentials, grants and member-only fields to the member. A pending request keeps the existing destination in use.

## Choose the execution path

- If the project uses PATH shims, invoke its normal build or test command once. `xt classify cargo test` explains an example without starting it. The shim may wait for capacity. Wrapping the same work in another job can take a second slot.
- For explicit placement inspect `xt targets --json`. Pick an allowed destination by capability and the project's requirements. A label describes an environment. It cannot grant access or prove a tool version. Use `--need tool:node@22` for a measured version if the project needs it.
- For a project that authorises a local target named `here`, an example is `xt run -t here --paid never -- cargo test`. Pass separate arguments after `--`. A single argument is a shell line. Preserve the requested working directory and command.
- A named target can allow payment by default. Use `--paid never` for work without paid overage permission. Confirm the destination itself is allowed before using a provider, including one with included minutes. Keep pending human decisions with the operator.
- For intercepted commands, `shim_capture` in `xt ps --all --json` reports whether output capture was off, opted out, incompatible with the caller’s streams or requested. Read the original log for joined callers. Never rerun a command just to recover missing output. A member can review future recording with `xt shims capture on`. Set `XT_NO_LOG=1` for a sensitive invocation.
- Keep commands that change the working tree local. With shims, `XT_NO_MOVE=1` keeps a command here and `XT_NO_MERGE=1` gives it its own execution. Review what leaves the machine before remote dispatch. Avoid adding dirty files, environment variables or secrets beyond the task's scope.
- Use a lease for repeated commands that need one slot. Run one command at a time. On SSH, `xt exec --sync` resets the checkout to the local tree and can discard remote edits. Release only a lease you own by its exact ID after its work finishes. Passing a target name to `xt release` can lift a hold.

## Recover the result

Save the run ID from stderr. Check `xt ps --all --json` and `xt logs --placement RUN` before deciding how to proceed. If the run ID is unknown, try `xt logs --recent 3 --failed -n 40 --json` for the last lines of recent failures. For explicit jobs use `xt logs RUN -n 80` and, when collected, `xt results RUN --json`. Narrow output with `xt logs RUN --search failed -i -C 2 --limit 4 --json`. The `xt_logs` MCP tool accepts `run` or `recent` with these filters. Resume by passing the last complete JSON line’s `next` as `from` for that run. Shims leave normal output on the original streams.

A lost connection or exit 125 can follow an actual execution. Inspect the original run before retrying. If the outcome remains unknown, report its ID and the uncertainty. Never launch a duplicate to get a missing receipt. Include the target, exit status and relevant test failures in the result. Keep private paths, credentials and unrelated logs out of shared reports.
