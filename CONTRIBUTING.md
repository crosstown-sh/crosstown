# Contributing to Crosstown

Thanks for helping. This guide covers building Crosstown, running its checks and sending a change.

To report a security problem, don't open an issue. Follow [SECURITY.md](SECURITY.md) instead.

## What you need

- **Rust.** `rust-toolchain.toml` pins the compiler, with Clippy and rustfmt. `rustup` installs it on the first `cargo` command.
- **Python 3.11 or newer** for the packaging scripts and their tests.
- **Node 22 or newer** for the [site](site/README.md) and the optional browser trials.
- **macOS or Linux.** Tests use disposable state, and they need permission to bind loopback ports.

## Build

The workspace builds `xt` and `xtd`. The desktop menu, `xt-tray`, is a separate crate in `tray/`.

~~~sh
cargo build --locked --release --bins
cargo build --locked --release --manifest-path tray/Cargo.toml
~~~

To try a build without touching an existing installation, follow [Developer builds](README.md#developer-builds) in the README. It uses its own build directory, configuration and state.

## Check

Run these from the checkout before you send a change.

~~~sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --no-fail-fast -- --test-threads=2

cargo fmt --check --manifest-path tray/Cargo.toml
cargo clippy --locked --manifest-path tray/Cargo.toml --all-targets -- -D warnings
cargo test --locked --manifest-path tray/Cargo.toml -- --include-ignored --test-threads=1
python3 -B -m unittest discover -s tray -p 'test_*.py'
~~~

If you changed the site, also run its tests:

~~~sh
cd site
npm ci
npm run build
npm test
~~~

Some trials are ignored by default because they start real local services, need a release build or need a browser. A guide that documents a feature usually ends with the command that tests it. [Repeat the checks](docs/tray.md#repeat-the-checks) in the desktop guide and the [site README](site/README.md) cover the desktop app and the site.

### Release-build and browser trials

Trials that run the release programs use a separate build directory, so they never touch an existing installation:

~~~sh
cargo build --locked --release --target-dir target/standalone-check --bins
~~~

Most Python trials in `tests/` use `target/standalone-check/release` by default. Set `XT_TEST_BINS` to another directory to check a packaged build instead.

The browser trials (`node tests/standalone-*.mjs`) need Playwright, its matching Chromium build and Ajv 8 available to Node. Point `NODE_PATH` at a directory containing these modules, and set `XT_TEST_CHROMIUM` to use a specific Chromium executable. Trials that take `--schema` also need Ajv 8. They validate requests and responses against the schemas in `docs/`.

## Send a change

1. For anything larger than a small fix, open an issue first, so we can agree on the approach before you write it.
2. Fork the repository and make your change on a branch.
3. Keep each pull request to one change. Add or update tests with it. A bug fix comes with a test that fails without it.
4. Update the guide in `README.md` or `docs/` that describes what you changed.
5. Run the checks above, then open a pull request against `main`. Say what changed, why, and how you tested it.

## Writing

The guides use British English and short, plain sentences. Say what a command does and what the reader sees. Use example names such as `box`, `studio.example` and `192.168.1.23`, never a real host, account, key or token.

## Licence

Crosstown is licensed under either of the [Apache License, Version 2.0](LICENSE-APACHE) or the [MIT licence](LICENSE-MIT), at your option.

Unless you explicitly state otherwise, any contribution you intentionally submit for inclusion in Crosstown, as defined in the Apache-2.0 licence, shall be dual licensed as above, without any additional terms or conditions.
