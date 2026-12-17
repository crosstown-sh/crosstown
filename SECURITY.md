# Security policy

Crosstown runs commands on other machines, holds provider credentials and installs signed updates, so we take reports seriously.

## Report a vulnerability

Please report it privately. Don't open a public issue, pull request or discussion.

- **Preferred:** use GitHub's private vulnerability reporting. Open the repository's [Security tab](https://github.com/crosstown-sh/crosstown/security) and choose **Report a vulnerability**, or go straight to [a new advisory](https://github.com/crosstown-sh/crosstown/security/advisories/new).
- **Email:** [matt@tinytiger.studio](mailto:matt@tinytiger.studio).

Include what you can of:

- the affected component (`xt`, `xtd`, the desktop app, the local console, the install script or the site) and its version (`xt --version`);
- the platform;
- the steps to reproduce, and what an attacker gains;
- any proof of concept, logs or configuration, with real hosts, keys and tokens removed.

## What happens next

We'll acknowledge the report, confirm whether it's a vulnerability and agree a disclosure date with you. We'll credit you in the advisory unless you'd rather we didn't.

## Supported versions

Security fixes go into the latest release. Install it, or apply it with [signed updates](docs/updates.md).

## Scope

In scope:

- the `xt` client, the `xtd` worker and daemon, and the desktop app;
- the local API and console, including pairing, signed rosters and terminal sharing;
- the release signatures, update manifests and `site/install.sh`.

Out of scope:

- providers that Crosstown connects to, such as GitHub, CircleCI, AWS and Oracle Cloud. Report those to the provider.
- commands you choose to run on a machine you control. A target runs what its configuration allows, as described in the [threat model](docs/threat-model.md).

The [threat model](docs/threat-model.md) describes what Crosstown protects and which design requirements are still release gates.
