# Tools on demand

A project can ask for Node 22 while the machine normally runs Node 20. With an approved Node 22 package, Crosstown can run that job in a private environment. Other terminals and concurrent jobs keep their own versions.

The machine owner controls the package contents and source. Enabling the option lets an authorised job trigger a download and execute that code with the worker account's permissions. Use trusted host jobs and a protected state directory. The private PATH does not isolate untrusted programs.

## Configure the machine

1. Choose a trusted, relocatable executable for this OS and architecture. Verify its provenance and exact release. Get the SHA-256 from a trusted release manifest or your own verified build.
2. Save a [catalogue](../examples/toolchains/toolchains.toml) as `toolchains.toml` in the local Crosstown state directory (`XT_STATE_DIR` when set) or in the worker's `work_dir`. The service account must own the file. Use mode `0600`. Symlinks and group or world writable files are refused.
3. Set `toolchains = true` on the owned host target. The default is off. A [local target example](../examples/toolchains/target.toml) is included. SSH and paired `xtd` workers need a native helper that supports `managed-inventory`. Provider jobs and container images retain their own environments.

```toml
[[package]]
tool = "node"
version = "22.22.3"
source = "/opt/approved/node"
sha256 = "REPLACE_WITH_64_LOWERCASE_HEX_DIGITS"
```

A source is an absolute path to a regular file on the executing machine or a public HTTPS URL. Use a final URL without credentials, query parameters, fragments or redirects. The client never supplies a download address. Probes list the tool, version, package checksum and a fingerprint of the owner's entry. Keep the source free of secrets.

Use a [built-in name](../README.md#choosing-a-machine-by-software) or a custom name with an exact dotted numeric version. Xcode must already be installed. Each tool and version pair must be unique. Up to 128 packages fit in a catalogue of at most 128 KiB. Order entries by preference.

## Register another tool

A machine can report an installed compiler, test runner or internal CLI without a change to Crosstown. Add an entry to the machine's `toolchains.toml`. A catalogue can contain probes alone, packages alone or both.

```toml
[[probe]]
tool = "acme-build"
executable = "/opt/approved/bin/acme-build"
version_arg = "version"
```

The machine must already find this file first on PATH. Use an absolute path to a real executable with the same filename as the tool. If another program shadows it or the check fails, the machine reports the tool as unverified. Protect the executable and its parent directories. A probe executes code as the worker account, including when someone requests an inventory. Use a command that only prints a version and exits.

```sh
xt targets --probe here
xt run -t builders --need tool:acme-build@3 --need 'acme-build>=3.2' -- acme-build test
```

The same version must satisfy both bounds. A configured `acme-build=5` tag can describe a machine but cannot fulfil this measurement. A plain tag by itself requests neither an additional probe nor a download.

For an approved fallback, use `[[package]]` with `tool = "acme-build"`, the exact version, source and checksum. Include `version_arg = "version"` there too if needed. A package entry never authorises a probe of a similarly named executable on PATH. When both entries exist, a matching installed version wins.

- Choose a lowercase ASCII letter followed by up to 31 lowercase letters, digits, underscores or hyphens. Built-in tools, their command names and aliases, and Crosstown's reserved names are unavailable.
- The single version argument defaults to `--version`. Custom entries can also select `version`, `-version` or `-V`. The first output line must contain a dotted numeric release such as `v3.2.4`. Paths, extra flags and version commands cannot come from a job or repository.
- Register up to 16 installed probes per machine. Each request can select up to 32 tools. Use `--need project-tools` for custom entries in `.tool-versions` or `mise.toml`. With a direct command such as `acme-build test`, `--need tool:acme-build` also checks that command's project pin.

## Try a run

```sh
xt targets --probe here
xt run -t here --need cap:toolchains --need tool:node@22 -- node --version
xt run -t here --need project-tools -- npm test
```

A probe only reads the catalogue and checks installed software. `cap:toolchains` selects a target with this feature enabled. A tag alone never requests a package. Use `tool:NAME@VERSION` or supported [project pins](../README.md#choosing-a-machine-by-software). On each candidate, installed versions win if they meet all constraints. Otherwise Crosstown tries the first matching approved version. A request can still fail at staging, for example when the source is unavailable.

The selected tools appear on PATH before setup and the command. A setup script can change PATH again. A single Node binary supplies only `node`. Use a bundle with the corresponding package manager for `npm test`. A lease pins each package selected at acquisition, including its checksum and approval fingerprint. Each execution checks approval again. If the package changes, release the lease and acquire another one. Intercepted commands never request installation.

## Bundles

```toml
[[package]]
tool = "node"
version = "22.22.3"
source = "/opt/approved/node-tools.zip"
sha256 = "REPLACE_WITH_THE_ARCHIVE_SHA256"
format = "zip"
prefix = "node-tools"
also = ["npm", "npx"]
```

This example expects `node-tools/bin/node`, `node-tools/bin/npm` and `node-tools/bin/npx` as regular executable files inside the ZIP. Omit `prefix` for a top-level `bin` directory. Put any required libraries alongside the bundle's `bin`. Use `python3` for Python, `rustc` for Rust and `chrome-headless-shell` for the browser. Only the primary command and up to 16 named siblings are linked into the shared job PATH. Siblings cannot replace another inventory command. Supply separate catalogue entries for independently versioned tools.

The archive must preserve Unix executable modes. Replace symlinks with real files or relocatable launchers before packaging. The reader rejects unsafe paths and symlinks, including entries outside the prefix. Packages are limited to 512 MiB, 32,768 ZIP entries and 2 GiB of extracted files.

## Verification and recovery

Crosstown serialises cache fills by checksum in `toolchain-cache` next to the catalogue. Each use verifies the bytes again in a private file. Crosstown rechecks approval after staging, runs the fixed version probe with a stripped environment and checks approval again before handing off to the job. A failed check stops the run before setup. The private tools directory is removed at cleanup. The cache persists across jobs.

Use `xt logs --placement RUN` for the decision and `xt record RUN` for the signed evidence. Inspect `record.placement.decision.toolchains` and `record.usage.toolchains`. If a cached package fails verification, check the original release and catalogue, then remove only the affected checksum file while that machine is idle. Do not replace a checksum merely to silence a verification error. Removing an entry withdraws approval for subsequent staging, including cached copies. Already running programs continue.
