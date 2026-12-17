# Warm pools

A warm pool keeps an [external machine](external-machines.md) ready between commands. It suits bursts of work from one trusted workspace when starting a machine takes longer than checking the next change. **Idle time uses the provider allowance.** Both the JSON protocol and CLI adapters support the same settings. The default is off.

## Configure a target

In [Connections](connections.md#review-limits-and-machine-settings), select **one-slot** and optionally set warm hours in UTC. For manual setup, add these fields to the target in the [render example](external-machines.md#configure-an-offer). Keep the other fields including the provider, machine lifetime and included minutes.

```toml
warm = 1
warm_hours = "09:00-19:00"
```

`warm` is the number of slots to keep ready, up to `slots`. One machine serves one command at a time. A window uses the 24-hour UTC clock, includes its start and excludes its end. It can cross midnight. Omit the window for all-day operation. A new rental needs at least two minutes left in the window.

Saving the configuration, viewing a target and starting the tray leave the pool off. A member starts the foreground supervisor explicitly. Scoped agents can borrow through ordinary admission. They cannot start a pool.

```sh
xt warm render --once
```

This can start real machines. Use it only with a trusted adapter and a confirmed allowance. With `--once` the supervisor attempts one set of rentals, waits for them to retire and exits. Without it, the supervisor waits through holds and closed hours and replaces retired machines when capacity and allowance permit. A provider error stops supervision. Run only one supervisor per target and share the same client state directory across submitting shells.

From another shell, check capacity and submit work as usual.

```sh
xt targets
xt left render --timeout 5m
xt run -t render --timeout 5m -- 'make test'
xt usage
```

`cap:warm_pool` selects a target configured for this feature. A normal cold rental can still be placed when an eligible slot and sufficient minutes are available. `xt targets --json` lists ready machines separately from cold free slots, with their slot numbers, UTC expiry in Unix seconds and whether they have a workspace binding. `xt left` checks the current checkout’s default workspace. Explicit workspace overrides and source-free commands can have a different binding.

## Sharing and cleanup

The first borrower binds the machine to its workspace name and authenticated principal. All local commands without an agent key share the local identity. Use separate credentials for independent agents and distinct workspace names for unrelated repositories. Files, processes and caches can survive between commands. Keep pools off for workloads that require a fresh machine or run untrusted code.

Each borrower takes an exclusive lock. The adapter rechecks the provider claim, SSH endpoint and worker platform before delivery. A different workspace or identity waiting for the slot causes the idle machine to retire. A command must fit before expiry with a minute left for cleanup. A command without a timeout inherits the remaining bound. No command extends the provider lease.

The supervisor reserves the maximum billable lifetime from the provider’s included minutes under the queue lock. Waiting commands take priority over replacement machines. At the end, the receipt settles the rental once, including startup and idle time. Each command keeps its own exit status, elapsed time and a reference to the rental in its record. A rental contributes no extra command to the run count.

In `xt usage --json`, `warm_pool_minutes` and `warm_pool_held_minutes` are subsets of billed and held minutes. `warm_pool_seconds` measures settled machine lifetime. For example, a 30-minute rental with two short commands consumes up to 30 included minutes at unit rate. The same reservation covers both commands. Minimum periods and rate multipliers apply per rental.

- Use Ctrl-C to drain the supervisor or `xt hold render` to stop new placements on the whole target. Current commands finish within their deadlines. Changing the configuration file drains the pool, even if only a comment changed. Restart the supervisor to use the new settings.
- Use `xt cancel RENTAL_ID` to retire one machine and leave the other slots running. Continuous supervision can replace it. Use the command’s own ID to stop that command.
- If a borrower disappears with an uncertain remote process, the supervisor retires the machine. If the supervisor dies, a live borrower prevents cleanup until it leaves. The provider’s hard expiry still applies.
- For a lost receipt, inspect `xt reconcile RENTAL_ID`. Use `xt sweep render` for identified orphaned rentals or `xt cancel RENTAL_ID` for explicit cleanup. The reservation remains until termination is confirmed. Recovery never repeats the command or create request.

The [integration tests](../tests/external.rs) use local simulators. Provider-side expiry, billing and deletion still need live verification. External machines remain limited to included minutes.
