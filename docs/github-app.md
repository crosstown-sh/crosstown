# Run a project with its own GitHub App

Use this for builds or tests of a private GitHub.com project you control. Crosstown runs the command in that project's Actions workflow. The App belongs to you or your organisation. There is no Crosstown account, hosted signing service or shared App key.

The [local tests](../tests/github_app.rs) use a simulated GitHub API and a bare Git repository. A live installation, real keychain and hosted runner still need a trial. Start with a disposable private project and a separate config and state directory. Existing token targets keep working.

## Set up one project

1. Register a GitHub App under the project owner. Give it repository **Actions** and **Contents** read and write access, with read-only **Metadata**. Leave webhooks off. Use a dedicated App with no organisation or account permissions. Generate an RSA private key and keep the PEM outside all checkouts. Record the **client ID**. Crosstown signs [GitHub App JWTs](https://docs.github.com/en/apps/creating-github-apps/authenticating-with-a-github-app/generating-a-json-web-token-jwt-for-a-github-app) locally.
2. For one project, follow [Choose a runner](connections.md#choose-a-runner) to save the target, import the key, verify the installation link and download the workflow from **Runner setup**. For a shared provider, follow the manual steps below instead.

Add the provider and target below to your private `targets.toml`. Replace the client ID and project. Start with an explicit target and no included minutes. Set the runner label and branch to match the project. Keep the provider name stable because it also identifies the pool in the ledger.

```toml
[providers.builds.github_app]
client_id = "Iv1.example"
# installation_id = 12345678    # Optional pin after installation

[targets.ci]
kind = "github"
provider = "builds"
repo = "example/project"
runs_on = "ubuntu-latest"
branch = "main"
workflow = "xt.yml"
auto = false
included_minutes = 0
```

You can also add the target through the [console provider form](console.md#connect-a-provider). [See the example configuration](images/github-app-setup.png).

3. From the project checkout, import the PEM from standard input. This replaces the key for the same client ID in the current user's system keychain. Check the printed installation link before opening it. Only the last command asks the browser to open.

```sh
xt setup github --target ci --store-key < /private/path/to/app.pem
xt setup github --target ci
xt setup github --target ci --install
```

4. On GitHub's [installation page](https://docs.github.com/en/apps/sharing-github-apps/sharing-your-github-app), select the owner and **only this repository**. Finish installation there. If you know the installation ID, pin it on the provider. Each target using the provider must then belong to that installation.
5. Run `xt setup github --target ci --write` in the matching checkout. It creates a missing `.github/workflows/xt.yml` locally, leaves an identical file alone and refuses to replace a different file. It never commits or pushes. Review the workflow, including who can dispatch it and which runners it could reach. Merge it through the project's normal review process onto the default branch. If the configured branch differs, keep the same file on both.
6. Run `xt doctor` in the trial configuration. It checks all configured targets. To compare a stale workflow after an upgrade, use `xt setup github | diff -u .github/workflows/xt.yml -` and review changes before updating it.

## Allow a first run

The example starts with zero included minutes. Set `included_minutes` to the amount allocated to this pool and `minute_rate` to the runner's multiplier only after checking the account. The App has no account billing access. Leave `billing` and `reconcile_usage` unset. The local allowance cannot see other users' consumption or guarantee a zero invoice. Keep the provider's own spending controls in place.

```sh
xt left ci --timeout 5m
xt run -t ci --need cap:project_repository --paid never --timeout 5m -- make test
xt usage
```

Use the project's own test command. The run reserves the command timeout plus setup and collection time. The [admission rules](../README.md#reconciling-a-provider-allowance) also apply to other targets sharing the pool. Keep any unrelated jobs in that account in mind when setting the local limit.

## What gets sent

The checkout needs one local `origin` URL matching `owner/repo` on GitHub.com. HTTPS and GitHub SSH origins work. For `--files`, the enclosing checkout must match. Sending uncommitted files still requires the usual [source policy](../README.md#running-with-selected-files). A matching Git config is an accident check. Anyone with write access to that config can change it.

Crosstown requests a [short-lived installation token](https://docs.github.com/en/apps/creating-github-apps/authenticating-with-a-github-app/generating-an-installation-access-token-for-a-github-app) for exactly the named repository. It refuses an unverified owner, suspended installation, wrong pin, absent or broader scope, unexpected permissions, public project, inactive workflow or differing workflow contents. Git and the API share a token in memory. The next operation refreshes it when two minutes or less remain. A refresh failure stops the operation. It never falls back to a personal token. Leave token, push URL and credential host overrides unset.

The client pushes a parentless snapshot to `xt/<run>` without the project's workflow definitions. The job checks out that commit by ID. No `xt/base` ref is maintained. Repository readers may see source, command inputs, logs and outputs. Deleting a ref does not erase those data. Check other integrations that observe branch creation and deletion. Use trusted runners and never put secrets in the command.

A lost dispatch reply triggers a lookup by run title. The client never dispatches a second time to recover it. Run `xt reconcile` to check outstanding jobs and `xt sweep ci` for leftover refs. A moved ref is left alone. Keep the original project, App ID, installation pin and branch configured until the jobs and cleanup finish.

## Key management

The system keychain entry is shared by client ID across local configurations. After draining all dependent targets, `xt setup github --target ci --remove-key` removes the local entry. Revoke compromised keys and installations on GitHub too.

Alternatively, put `key_command = ["/absolute/path/to/reader", "app-key-name"]` inside the provider's `github_app` table. Use a trusted executable that writes just the PEM to standard output. It runs directly from `/` with a minimal PATH and the user's HOME when available. Do not put key material in the arguments. The store and remove commands are disabled in this mode. The same account can access the reader or keychain, so use a separate account for untrusted local work.
