# boat

[boat](https://boat.dev) rents Linux sandboxes by the second. Crosstown can use boat in two ways.

- **boat CI** runs GitHub Actions jobs on boat runners through the existing GitHub connector.
- **Direct sandboxes** create one boat sandbox for each job through boat's API, with your own key. The driver is built into Crosstown, so there is no adapter to install.

Both use your own boat account. Crosstown never shares an account, a dashboard login or an API key with anyone else.

## Check the account first

boat bills sandboxes per second from creation to deletion. Every account needs at least the $20/month plan. The larger sizes need the $100 or $250 plan. Crosstown counts minutes against the allowance you enter, but it can't see boat's invoice. The plan minimum and any snapshot storage are yours to account for. Keep boat's own spending limits in place.

boat runs only in the EU: Germany, Finland and France. Its API has no region setting, so boat chooses. Check that the workload and its data may run there.

Read boat's terms of service, in effect from 12 October 2026. These sections matter most:

- **Section 2.** You may not share, sell, rent, transfer or resell your account, trial, credentials or API keys without boat's written approval.
- **Section 6.** You may not rent, sublicense, resell or broker accounts, credentials or API keys. You may not use sandboxes to park idle compute or to get around rate limits.
- **Section 8.** You may give your own end users sandboxes without approval. Never give them your account login, dashboard, credentials or API keys.

Crosstown keeps within these terms. Each member uses their own key on their own account. A job runs in a sandbox with no boat credential in it. Crosstown deletes each sandbox after its job, and it waits out boat's rate limits instead of working around them.

## Run GitHub Actions on boat CI

An admin connects the repository or organisation first. `boat ci connect` installs the boat CI GitHub App. Use `boat ci connect --org acme` for an organisation. Runners for one repository need the App's **Administration: write** permission. **Boat CI for orgs** asks for the organisation permission **Self-hosted runners: write** instead.

Open [Connections](connections.md#choose-a-runner) and choose **boat CI**. Pick a size, then set up the workflow and project App as for any [GitHub runner](github-app.md).

| Label | Size | Price | Plan | `minute_rate` |
| --- | --- | --- | --- | --- |
| `boat-small` | 2 vCPU, 4 GB | $0.00175/min | $20/month | 0.5 |
| `boat` | 4 vCPU, 8 GB | $0.0035/min | $20/month | 1 |
| `boat-large` | 8 vCPU, 16 GB | $0.007/min | $100/month | 2 |
| `boat-xlarge` | 16 vCPU, 32 GB | $0.01944/min | $250/month | 5.56 |

The rate counts each size against a `boat` minute. Change it if your allowance is in dollars or in another size. boat doesn't document the runner's CPU architecture, so Crosstown adds no `arch:` tag. A job that needs one should check it.

A label can take boat's options after a slash. `boat-large/debug` keeps a failed sandbox for 30 minutes so you can look at it. That time is billed. `boat/from=warm-cache` starts from a saved snapshot. The options can be combined, as in `boat/from=warm-cache/debug`. Crosstown accepts no other options.

```sh
xt connect boat-ci --name boat-builds --set repo=team/project \
  --set runs_on=boat-large --set auth=github-app \
  --set client_id=Iv1.example --dry-run
```

boat doesn't charge for the start of a job. The GitHub connector measures job time, while boat bills the sandbox from creation to deletion. Those clocks can differ.

## Rent a sandbox for each job

Create an API key in boat with full sandbox access. A read-only key can't create sandboxes. Keys expire after 30 days unless you choose otherwise.

```sh
xt connect boat --name sandbox --set account=team \
  --set 'offer=size=large|size=default' \
  --set included_minutes=60 --set max_job_minutes=10 --dry-run
xt login boat-sandbox --token-stdin < /private/path/to/boat-key
```

Omit `--dry-run` to save. The account is a label of your choice that marks your sandboxes. Use one per boat account. An offer is a boat size: `small`, `default`, `large` or `xlarge`. Crosstown tries them in order. The rate defaults to that of the largest size you list, so the allowance covers whichever size runs.

Without a stored sign-in, Crosstown reads the key from `BOAT_TOKEN`. A stored sign-in for that variable always comes first. The key must begin with `boat_`. It goes only to `https://boat.dev/api/v1`. It is never logged or recorded, and neither the SSH client nor the job can see it.

### Included minutes only

Until a live trial has been recorded, a boat sandbox runs only on included minutes, as with any external machine. There is no way around this. Set `included_minutes` to the minutes you are prepared to spend from your plan. `--paid always` can't override it.

### What happens during a job

1. Crosstown records its intent, then creates the sandbox. The request names it after the job and labels it with the job and your account. It also tells boat to archive it when the job's limit runs out, even if Crosstown has gone. The claim's name goes in the `Idempotency-Key` header.
2. Crosstown waits for the sandbox to be ready. It registers a new login key for this job and pins the host key that boat reports. A host key, address or port that changes before the job starts stops the job before any code is sent. Crosstown then deletes the sandbox.
3. The job runs over SSH. Crosstown deletes the login key when it closes the last connection.
4. Crosstown deletes the sandbox and waits for boat's deletion to finish. It counts the sandbox as gone only after that. It charges the seconds boat reports. If boat can't report them, it charges the whole reservation.

If boat is full, rate-limited or unavailable, it says so and creates nothing. Crosstown tries the next size. It leaves that size, or your whole account, alone until boat's retry time has passed. Until then, a group sends work to its other targets. The job that got the refusal doesn't move to another target. It ends with exit code 125 and costs nothing.

If boat asks for a paid plan, Crosstown pauses the account for ten minutes. A rejected key names the `xt login` command to use.

### Recovery

A job whose create reply was lost keeps its slot. `xt reconcile` finds the sandbox by name and labels. `xt cancel RUN` deletes it. Crosstown never sends a create twice, so boat's 24-hour idempotency window can't start a second sandbox. boat never queues a start, so a create that boat didn't record by the job's expiry never will be. After the expiry, Crosstown counts a sandbox that boat doesn't list as never made. It charges the whole reservation.

A deletion that boat hasn't finished stays open. `xt reconcile RUN` checks it again later. `xt cancel RUN` asks boat to delete it again, which is safe.

`xt sweep NAME` lists all your account's sandboxes, archived ones included. It deletes the sandbox of any job whose `xt` process has gone. It reports the other sandboxes with Crosstown names but doesn't touch them. Crosstown has no proof it owns them. Delete those yourself in boat once you've checked them.

### Limits

- A boat sandbox can't be in a [warm pool](warm-pools.md). It can't use the [rental watchdog](rental-watchdog.md) either. boat's own expiry archives the sandbox. It doesn't delete it.
- An archived sandbox's disk stays for at least 14 days. boat doesn't charge for compute while a sandbox is archived. Check its storage terms.
- Only the size can vary between offers. boat's other create options aren't used.
- The default directory is `/tmp/crosstown`. Change it if your image needs another.

## What is still unverified

The [fixture](../tests/boat.rs) runs every step above against a fake of boat's documented API on this machine. It doesn't contact boat. Real boat may differ in places, so a live trial must confirm these points:

- the login user and SSH port boat reports, and whether a sandbox accepts the registered key straight away
- the CPU architecture of each size
- whether `GET /sandboxes` with all states lists archived and cancelled sandboxes, and whether name and label filters can be combined
- how long a deletion takes, and that `seconds` from `/usage` matches the invoice
- that boat's own expiry archives a sandbox whose `xt` process has gone
