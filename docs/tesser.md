# Tesser runners

The [example target](../examples/tesser-actions/target.toml) uses the existing GitHub connector for an organisation that already has Tesser runners enabled. The [provider definition](../examples/tesser-actions/provider.toml) gives the targets a common label, project App credentials and a shared spending restriction. Crosstown does not need a Tesser token for this path. A run consumes provider resources. The example leaves automatic routing off and the included allowance at zero.

## Check the account first

Tesser's [GitHub Actions guide](https://tesser.sh/docs/github-actions) explains how an organisation connects its own GitHub account. The Tesser GitHub App supplies runner capacity. Separately, the [project GitHub App](github-app.md) you control lets Crosstown verify a private project, push its snapshot and dispatch its workflow. Check runner group access, organisation policy and repository permissions before setting an allowance.

The example uses `tesser-2vcpu-no-snapshot`. Tesser documents the available [runner labels and disk behaviour](https://tesser.sh/docs/reference/rules#github-actions). The clean-disk variant avoids reusing a previous job's working disk. Keep the runner label, architecture, size tags and accounting multiplier in sync when choosing another size. Only use this for builds or tests of the named private project.

Review [Tesser's terms](https://tesser.sh/terms) for the account and workload. In particular, providing hosting to others or reselling the service requires separate permission. The standalone configuration uses the organisation's own subscriptions. It grants no third-party access.

## Connect one project

Open [Connections](connections.md#choose-a-runner), choose **Tesser**, then select the runner size, disk policy and **github-app**. Enter the project and App client ID. Review the proposed capabilities and rate. After saving, use **Runner setup** for the installation link and workflow. A terminal can review the same setup with `xt connect tesser --name tesser-ci --set repo=example/project --set auth=github-app --set client_id=Iv1.example --dry-run`.

For another runner on the same account, choose [Reuse provider](connections.md#reuse-a-provider) or review `xt reuse-connection tesser-ci batch --set runs_on=tesser-4vcpu-no-snapshot`. Confirm the multiplier for that size before saving. For custom configuration, use a common provider as shown below. Avoid allocating the full allowance separately to each target.

## Preview the configuration

Run the following from the Crosstown source tree. `--dry-run` validates the local config and makes no installation or runner request.

```sh
xt add tesser-ci --from examples/tesser-actions/target.toml \
  --provider-from examples/tesser-actions/provider.toml --dry-run --json
```

Copy both bodies to a private directory. Replace `example/project` and `Iv1.example` in the copies. Keep private key material out of the files. Preview those paths again, then omit `--dry-run` to save the provider and target. To reuse the same provider on another project, omit `--provider-from`. In the project checkout, follow [project setup](github-app.md#set-up-one-project) for key storage, installation, workflow review and `xt doctor`.

## Set an allowance

Use `xt targets --json` to check `included_only`, `project_repository` and the inherited `pool=tesser` label. A zero allowance refuses the following request before authentication, even when a caller explicitly allows paid work.

```sh
xt left tesser-ci --timeout 5m
```

Tesser [charges for box uptime](https://tesser.sh/docs/reference/rules#github-actions). The GitHub connector measures job duration. Those clocks can differ. The local limit is an admission limit on estimated minutes. It cannot determine the organisation's remaining credit, enforce the provider's invoice or see unrelated use. Keep [Tesser's spend limits](https://tesser.sh/docs/reference/rules#spend-limits) in place. Only allocate a conservative amount already covered by the account. Use the same `included_minutes` across all targets sharing the pool and a suitable `minute_rate` for each size.

With a confirmed allowance, runner connection and project workflow, an example project command is

```sh
xt run -t tesser-ci --paid never --timeout 5m \
  --need pool=tesser --need cap:project_repository -- make test
```

The [fixture](../tests/github_app.rs) checks the exact dispatched label, shared allowance, project matching and refusal at zero. It does not prove runner availability or real-world billing. A live trial remains outstanding.

## Direct SSH rentals

This is a separate connection. Tesser's [box creation API](https://tesser.sh/docs/api-reference/boxes/create-a-box) and [box inventory](https://tesser.sh/docs/api-reference/boxes/list-boxes) expose data compatible with Crosstown's [pinned SSH transport](external-machines.md#pin-ssh-keys-from-the-provider).

| Provider field | Adapter responsibility |
| --- | --- |
| `boxId` | Bind the immutable allocation ID to the original account and lease. |
| `power`, `ip`, `sshPort`, `hostKeys` | Withhold the address until the box is awake with a complete endpoint. Return address, port and public keys from the authenticated inspection. |
| Creation idempotency key | Preserve the claim identity across a lost response. Never submit a new creation as a recovery probe. |

The documented create parameters do not establish an absolute per-box expiry or a durable, queryable lease tag. Tesser's [idle behaviour](https://tesser.sh/docs/reference/rules#boxes-and-sleep) depends on activity. Sleep can preserve running processes. A direct connector still needs independently enforced expiry, durable proof of ownership after losing a creation reply and final charge evidence. Until then, the example only selects a GitHub Actions runner. Do not register a billed box as an owned SSH machine.
