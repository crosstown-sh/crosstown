# Provider sign-in

A member can sign in once for several targets that share a provider. A profile supports either browser authorization with a public OAuth client or importing a token from a pipe. Crosstown keeps the access token in macOS Keychain or the Linux Secret Service by default. A trusted credential helper is optional.

Configuration and inspection never start a sign-in. A scoped agent can run on an authorized target but cannot manage the provider login. Keep secrets out of TOML, command arguments and setup forms.

## Connect a machine or job adapter

For a new connection, open [Connections](connections.md#sign-in-to-an-adapter) and choose **oauth** on either adapter. For manual setup, add a login profile to the provider in the [external machine example](external-machines.md#configure-an-offer). The same fields work with an [executor](external-executors.md#example). The variable in `token_env` must appear once in the adapter's `env` array. Use the variable the adapter expects.

```toml
[providers.studio.login]
token_env = "STUDIO_TOKEN"

[providers.studio.login.oauth]
client_id = "public-application-id"
authorize_url = "https://accounts.example.org/authorize"
token_url = "https://accounts.example.org/token"
scopes = ["jobs:read", "jobs:run"]
port = 28711
```

Replace these illustrative values with the public client details from the provider. With `xt add --provider-from` or **Provider or CI service**, use the relative headers `[login]` and `[login.oauth]` in the provider body. Keep the existing `[machine]` or `[executor]` section.

Register `http://127.0.0.1:28711/callback` for the client, or change the port to one allowed by the provider. If it permits dynamic local ports, use `port = 0`. A CLI `--port` takes priority over the profile. Use full HTTPS endpoints without credentials, queries or fragments. For local development both endpoints may use HTTP on 127.0.0.1 with explicit ports.

```sh
xt login studio
xt login studio --status --json
xt targets
```

The browser and client must be on the same machine. The provider must support authorization code with PKCE S256, a public client and a JSON bearer token response. The callback waits up to five minutes. Crosstown sends the authorization code and verifier to the configured token endpoint once and refuses redirects. It retains the access token and optional expiry. It discards refresh tokens. Repeat sign-in before expiry, especially for long jobs or [warm pools](warm-pools.md).

Only the trusted adapter gets the token in the declared variable. Other listed variables still come from the client environment. If the credential is missing, malformed or expired, the adapter cannot fall back to an ambient value for that variable. Keep adapters under your control. Their code can read their own environment.

## Import an existing token

Omit the entire `[providers.studio.login.oauth]` section. Keep the login table and `token_env`. Pipe a token from a trusted source. For example, if you have a private, short-lived input file, use

```sh
xt login studio --token-stdin < "$PRIVATE_TOKEN_FILE"
```

The command accepts one line of visible ASCII, up to 16 KiB, excluding double quotes and backslashes. A single trailing LF or CRLF is removed. There is no inferred expiry or remote validation for imported tokens.

## Connect CI

For token-based GitHub Actions, set `provider = "builds"` on each GitHub target using this account. Declare an empty login table for stdin import, or add the OAuth section above with that provider's public client settings.

```toml
[providers.builds.login]
```

```sh
xt login builds --token-stdin < "$PRIVATE_TOKEN_FILE"
```

A CI profile uses the connector's standard API and credential destinations. Omit `login.token_env`, target token overrides, custom API URLs and extra credential hosts. GitHub uses the default HTTPS repository. [GitHub App](github-app.md) targets have their own credentials. For a CircleCI profile, use a custom name such as `team-ci`. CircleCI keeps its separate Git push credential. The original `xt login circleci` uses its own registration and storage and remains available without a profile.

Each login covers a single connector type. Use a different provider name for a different account or connector. Existing configurations without a login profile keep their current authentication.

## Check and remove access

`xt login studio --status` reads local storage and checks the known expiry. Exit 0 means a usable entry was found. Exit 1 means the entry is expired or unavailable. The JSON status distinguishes `expired` from `unavailable` and includes the known expiry for an expired entry. A local check cannot detect revocation by the provider. Add `--json` for the provider name, method, storage, status and optional expiry in Unix seconds. The token is never part of the result.

`xt login studio --forget` removes the local credential. Revoke it separately at the provider if necessary. Do this before changing the profile. A change to the provider name, connector, login settings or adapter definition can select a new storage entry, leaving the old one under its original key.

Finish work and settle open charges before removing a login. Active provider work blocks replacement too. If the owner died and cleanup needs a working credential, restore access to the same account and run `xt reconcile`. A credential change holds back new admissions for that provider while leaving the rest of the queue available. Clients must share the state directory for that coordination.

## Desktop review

Run `xt ui --onboard` and open **Sign in** on the target. Check both destinations and the requested permissions. Continue to the provider in a new tab and return to the review for the result. Closing the dialog leaves the authorization pending. Use **Cancel sign-in** on the target to stop waiting. **Check sign-in** reads local storage on demand. The console keeps the dated result in memory for targets sharing this profile. It marks a known expiry when it passes without reading the store again. A configuration change or restarting the console clears that result. Choose **Renew sign-in** to repeat authorization. A failed check can also mean the local store is locked. For token import, use the terminal command shown on the card.

A custom helper can execute local programs. The console requires both `--onboard` and `--submit` to use one. Keep a console with those permissions private. The CLI can manage the same profile without starting a console.

## Credential helper contract

For a headless machine, an optional `helper = ["/absolute/path/to/helper", "argument"]` in the login table selects an operator-controlled credential store. Crosstown appends an action and a scoped, opaque account ID as separate arguments. It clears the inherited environment, sets a fixed PATH and C locale, and starts the helper in `/`. Use absolute paths for dependencies. A call has a ten-second deadline.

| Action | Contract |
| --- | --- |
| `store` | Read one private JSON record from stdin and store it securely under the account ID. Crosstown reads it back to verify the write. |
| `get` | Write that exact record to stdout. Return nonzero if unavailable. |
| `erase` | Remove the record for this account. |

Return zero for success. Treat the entire record as secret. Do not log it. The [helper used by the tests](../tests/fake-login-store.py) handles synthetic values in a disposable directory and is unsuitable for real credentials.
