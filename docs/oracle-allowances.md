# Monthly compute allowances

An Oracle target has zero included hours by default. To count an allowance, add a table like this **once per tenancy**. Replace `oci` with a configured target name. The example's rates and limits are for an Ampere A1 account. Check your own subscription before enabling it for another account.

```toml
[targets.oci.oracle_allowance]
ocpu_hours = 3000
gb_hours = 18000
ocpu_sku = "B93297"
memory_sku = "B93298"
```

Keep the target's own `budget`, `currency`, `core_hour` and `gb_hour`. The figures below assume `budget = 38.0`, `currency = "GBP"`, `core_hour = 0.007987` and `gb_hour = 0.00119805`. Every Oracle target in this configuration with that tenancy shares the same allowance and budget, even across regions, provider aliases and machine sizes. Prices, budget, currency and explicit API endpoint must agree. List each instance once. Keep the same target names throughout the month so the client can match older ledger entries. Use a single state directory for everyone admitting work against the cap.

## How much fits

For each UTC month, the estimated compute charge is

```text
max(0, OCPU-hours − included OCPU-hours) × core_hour
+ max(0, GB-hours − included GB-hours) × gb_hour
```

At 16 OCPUs and 32 GB the CPU allowance lasts 187.5 hours. Memory stays included through 562.5 hours. With no other usage, £38 covers about 484.86 hours in total, including start and stop time. Smaller machines draw from both remaining balances at their own sizes. Block volume, network and other products are outside this compute calculation.

- `xt left oci --timeout 2h` refreshes the reading as needed and quotes a worst-case run. Exit 0 means it fits, 1 means wait and 2 means it does not fit. With multiple targets the same resources are spent only once. A held or occupied target still returns 1. A hold skips the live refresh. To update the live cache without disturbing a hold, use `xt usage --refresh oci` on a client that lists `--refresh` in `xt usage --help`.
- `xt usage --refresh oci --json` reads this tenancy’s Usage API and prints the current report. It requests no instance action, settlement or dispatch. Exit 0 indicates a current reading for the selected account. Exit 1 includes the conservative report when credit cannot be established. The dashboard sees the new cache on its next poll. Other accounts use their existing readings. Omit `--json` for just the selected balance. The option cannot be used with `--month`.
- `xt usage --json` reads cached data only. Inspect `oracle` under the first target name in lexical order for the tenancy. `reported` is the high-water reading, `local` includes elapsed open sessions, and `outside` is the additional recorded usage. `gross`, `free_used`, `estimated_charge`, `reserved`, `held` and `remaining` separate measured use from future commitments. A fallback reading grants no free hours. This forecast is for the current month. Old ledgers retain their original list prices.
- Plain `xt usage` requests a fresh reading and also settles instances. **It can stop a machine past its bound.** Use the JSON form when all you need is a report.

## What counts before dispatch

The client adds elapsed usage from active sessions to gross ledger quantities. It retains older session entries with core-seconds and GB-seconds, without rewriting them. New sessions split at UTC month boundaries. A retry of an interrupted close recognises an already appended month. A missing quantity on a billed legacy entry keeps its full cost and suppresses the allowance.

The client reserves the remaining time through the active session bound, plus any assigned run without a session yet. A request reserves the highest CPU and memory across allowed sizes for its timeout or maximum, start, linger and stop. A running session can make a quote conservative until it settles. Rechecking the actual shape under the queue lock before starting or extending a session keeps the same cap even with concurrent clients and `--paid always`. If the bound reaches the next month the final check also prices next month's part without unconfirmed credit.

## Reconciling reporting delays

The configured API identity must be able to read tenancy usage. Crosstown signs a [summarized usage request](https://docs.oracle.com/en-us/iaas/tools/python/latest/api/usage_api/models/oci.usage_api.models.RequestSummarizedUsagesDetails.html) for the UTC month through today. It groups daily quantities by SKU, resource and unit, reads every page and ignores unrelated SKUs. The cache under `machines/usage-*.json` uses hashes of resource identifiers. It stores no API key. A refresh takes place outside the queue lock. Clients share a successful read for two minutes and retry a failed one after 15 seconds.

For each resource, the higher of recorded and reported usage counts separately for CPU and memory. Other instances count in full. If Oracle reports more usage on a managed instance than the client can explain, that excess stays in the estimate when more local runs land. A partial or decreasing reading cannot erase known consumption. Missing SKU coverage, invalid units or quantities, an API failure or a reading older than five minutes removes the free credit and preserves known usage at list price. A damaged local ledger or session needs investigation before admission.

**The cap governs work admitted from this state directory.** Other clients and people can spend independently. Oracle may take hours to report their work. For external usage still in flight, reserve a conservative upper bound under the same table, for example `unreported = { ocpu_hours = 32, gb_hours = 64 }`. This additional reservation stays in place until the operator changes it. Avoid independent launches when their usage cannot be bounded. The client cannot cap an external actor's bill.
