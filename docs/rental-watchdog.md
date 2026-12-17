# The rental watchdog

An SSH job can outlive its submitting laptop. A rented machine can run `xtd` as an independent boot service that asks the provider to stop the machine when the lease ends. This is available to both [external machine adapters](external-machines.md). It is opt-in. Existing configurations and Oracle’s existing lease mechanism stay unchanged.

A provider must still enforce an absolute expiry. That covers a machine that never boots, a watchdog that cannot start, a volume that loses all state, or an unreachable stop API. Only the provider's final inventory and billing evidence release Crosstown's reservation. A watchdog acknowledgement alone cannot do that.

## Client configuration

In [Connections](connections.md#review-limits-and-machine-settings), set **Rental image watchdog** to **required** and enter the two paths from the image. For manual setup using the external provider example, add this setting to `[providers.studio.machine]`. Both paths are on the rented image.

~~~toml
watchdog = { xtd = "/opt/crosstown/xtd", socket = "/var/lib/xt-watch/beat" }
~~~

In `[targets.render]` the following settings give the holder a minute between renewals and cap total uptime at an hour.

~~~toml
lease_ttl = "60s"
uptime_max = "1h"
~~~

`lease_ttl` defaults to 60 seconds and accepts 6 seconds through 10 minutes. The client attempts renewal every third of that interval. `uptime_max` must cover `max_job_minutes`. When omitted, the uptime limit equals the job's reserved lifetime. The client also supplies a fixed expiry from the minutes reserved before creation. No heartbeat can extend it.

Use `--need cap:watchdog` when selecting a target. This is a connector guarantee. Adding a matching string to `tags` cannot enable it. Before delivering a helper or snapshot, the client verifies SSH, obtains the first renewal acknowledgement and rechecks the provider inventory. A missing or mismatched watchdog aborts delivery and requests cleanup of the verified resource.

## Provider and image setup

1. Bake a matching `xtd` and a trusted stop executable into the image. Run the watchdog under a dedicated service account. Keep its stop authority and state separate from the SSH workload account.
2. The JSON adapter receives `watchdog` on `acquire`. For declarative CLIs add `"{watchdog}"` as a complete argument to `create`. It expands to the same JSON object. The object contains `version`, `socket`, `public_key`, `started`, `expires_at`, `uptime_until` and `ttl`. Pass it unchanged into the image's trusted boot configuration. Validate the socket against the image's expected path.
3. Populate the binding from the actual account, machine name, lease tag and immutable resource ID. The boot script owns the choice of stop executable. Never take a stop command or credentials from a project, submitter or heartbeat.
4. Give the service a dedicated, persistent directory for one rental, owned by the service and writable only by it. Its group can permit the worker to traverse the directory and connect to the mode `0660` socket. Keep the state and lock files there across service restarts. Use a new directory for a new lease.
5. Start the service before advertising SSH readiness. Supervise it independently of SSH and restart it on failure. Keep machine and client clocks synchronised.

The [protocol schema](machine-protocol.json) describes the boot file, renewal policy and stop messages. An example boot file follows. The IDs, timestamps and public key illustrate the format. Generate them from the specific rental. All times except `ttl` and `startup_secs` are absolute Unix seconds.

~~~json
{
  "binding": {
    "account": "team-builds",
    "name": "xt-0123456789abcdef0123456789abcdef",
    "lease": "261215-132234-ab12cd34",
    "id": "machine-472",
    "watchdog": {
      "version": 1,
      "socket": "/var/lib/xt-watch/beat",
      "public_key": "REPLACE_WITH_64_LOWERCASE_HEX_DIGITS_FROM_THE_CLAIM",
      "started": 1893456000,
      "expires_at": 1893457800,
      "uptime_until": 1893459600,
      "ttl": 60
    }
  },
  "booted_at": 1893455990,
  "startup_secs": 180,
  "budget_until": 1893457800,
  "stop": ["/opt/studio/bin/stop-this-rental"]
}
~~~

The configuration must be a regular file owned by root or the service account with no group or world write permission. Supply an absolute path. The service stays in the foreground.

~~~sh
/opt/crosstown/xtd 1 watchdog /etc/crosstown/rental.json
~~~

## What ends the lease

- The first renewal must arrive by `started + startup_secs`. The default is 180 seconds and the supported range is 1 to 180 seconds. This includes provisioning time.
- Subsequent renewals expire at the signed issue time plus `ttl`. Each carries an Ed25519 signature over the exact rental identity, public policy and issue time. Only the submitting process holds the temporary private key. Future, replayed, altered or expired renewals fail. The service persists accepted renewals before acknowledging them.
- If the image was already up, set `booted_at` to its original boot time. The service subtracts prior uptime from the remaining limit. A later boot time cannot extend the original limit.
- `budget_until` can shorten the reserved lifetime. A trusted local metering service can lower it again by atomically publishing a decimal Unix timestamp in `budget-until` beside the socket. Write `0` for immediate exhaustion. Invalid contents cause a stop. Removing or increasing the file cannot undo a recorded reduction. This is a time limit derived from reserved usage. It does not query an account balance.
- A detected clock rollback across restarts or loss of the ability to persist renewals also ends the lease. The service uses elapsed time as a lower bound while running.

## Stop receipt

The service calls the configured argument vector directly, with a fixed system PATH, C locale, working directory `/` and no inherited credentials. Use a machine identity or credentials accessible only to the service. The stop program receives one JSON request on stdin.

~~~json
{"version":1,"operation":"stop","account":"team-builds","name":"xt-0123456789abcdef0123456789abcdef","lease":"261215-132234-ab12cd34","id":"machine-472","reason":"lease"}
~~~

The reason is `lease`, `uptime`, `budget`, `clock` or `state`. Independently verify all four identity fields against the provider. The operation must be safe to repeat and safe to race with normal release. On confirmed stop or confirmed prior removal, exit zero and return the same version, operation, account, name, lease and ID with `"ok": true`. An unverified result must never claim success.

Calls have a ten-second limit and a combined 64 KiB output limit. An unconfirmed response triggers retries with delays from one second to 30 seconds. When storage is healthy, the service saves stop intent before calling and confirmation after success. On restart it resumes an incomplete stop. It cannot accept renewals after deciding to stop. If storage fails, it still requests the stop and reports the write error.

## Local verification

Run `cargo test --locked --offline -j 1 watchdog -- --test-threads=1`. With the [isolated release build](../CONTRIBUTING.md#release-build-and-browser-trials), run `python3 tests/standalone-providers.py --watchdog`. These checks require local Unix sockets. The simulated machines and the [fixture stop program](../tests/fake-watchdog-stop.py) use disposable files. They never request a real provider operation.

A live image still needs a boot trial, a check of the stop authority and provider-specific verification of expiry, cleanup and the bill. Paid execution remains disabled for external machines.
