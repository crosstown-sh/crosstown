# Crosstown site

This is the static landing page, Three.js junction, queue simulation and documentation for Crosstown. No account, API, analytics or credentials are required. The Cloud section describes planned work.

The repository URL and licence name are constants at the top of `build.mjs`. The header, hero and footer link to that repository. In the browser, `src/stars.mjs` asks GitHub's public API for the star count once per session and shows just **Star** if the request fails, for example while the repository is private. The browser test answers that request itself.

The [connection catalogue](../src/onboard/catalog.json) supplies the service list at `/docs/connections/#library`. Each entry links to its setup guide and a read-only inspection command. Link directly to an entry with `#service-<id>`. All entries are present without JavaScript. The build reads only the public catalogue for this list.

The **Works with** section on the home page lists the same entries, grouped by category and labelled by how each one connects. `catalogue.mjs` maps each category to a group, and the build stops on a category without one. The featured boat line appears only when the catalogue holds the built-in `boat` connector. The build stops if that entry loses its `driver` or `boat-ci` leaves GitHub Actions.

## Deploy

The public site at https://crosstown.sh is a Cloudflare Worker that serves the static files in `dist` (`wrangler.jsonc`). `worker.mjs` runs first: it redirects plain HTTP and `www` to `https://crosstown.sh`, serves the install script (`install.sh`, copied into `dist` at build time) at `/install` and `/install.sh` as uncached plain text, and adds HSTS and other security headers. The script refuses to run until a release key is pinned in it; see [releasing.md](../docs/releasing.md). The Worker attaches the custom domain itself. Log in once with `npx wrangler login` on an account that holds the `crosstown.sh` zone.

~~~sh
npm run deploy:preview   # until launch: every page asks search engines not to index it
npm run deploy           # at launch
~~~

Both scripts build first. Canonical links, share cards, `sitemap.xml` and `robots.txt` use the `origin` constant in `build.mjs`. `src/share.jpg` is the 1200×630 share image, a still of the hero rendered with `?poster`. Downloads aren't part of the site. They go on GitHub Releases.

## Preview locally

Use Node 22 or newer. Run these commands from this directory.

~~~sh
npm ci
npm run build
npm test
npm run preview
~~~

Open the loopback URL printed by the preview server. It defaults to `http://127.0.0.1:4321/`. Override `PORT` to use another port. Rebuild after editing the sources. The static files use paths relative to the root of a domain. Use the staged directory below for a site with downloads. The build and preview do not publish it.

## Preview an app download

To offer a [private Mac preview](../docs/tray.md#package-the-apple-silicon-preview) on loopback, set `XT_PREVIEW_APP` to its absolute ZIP path when starting `npm run preview`. For [Linux builds](../docs/tray.md#package-the-linux-preview), set `XT_PREVIEW_LINUX_X64` and `XT_PREVIEW_LINUX_ARM64` to the respective absolute archive paths. Set `XT_PREVIEW_APP_INTEL` to the Intel Mac ZIP to add an Intel download beside the Apple Silicon app. These variables are optional on loopback. Use `Crosstown-VERSION-linux-x64-preview.tar.gz` and `Crosstown-VERSION-linux-arm64-preview.tar.gz` with a three-part numeric version. Restart the preview after replacing any archive. The server reads each selected file once at startup and shows the downloads and checksums on the first guide only. Run `npm run browser` with the same variable to verify the downloaded bytes. The archive and private link are never copied into `dist/`. The plain build describes installation. Staging adds the three verified downloads. The loopback server labels a Mac archive as notarised only if its filename and post-stapling SHA-256 match the verified entry in `packages.mjs`.

## The private 0.1.0 site archive

This archive predates GitHub Releases and isn't used to launch. [Deploy](#deploy) covers the public site. To check the archive, extract it at the root of a test domain with `index.html`, `assets/`, `docs/` and `downloads/` together. Serve directory indexes and preserve the download bytes. Smoke-test `/`, `/docs/`, `/docs/cloud/` and the three downloads. This release uses **Workspace setup and shims** and `xt add`.

The source guides have advanced beyond those binaries. They describe Connections and recent failure filtering. For the verified downloads, `npm run stage` uses the matching landing page, guides and search index from `releases/0.1.0/`. The regular `npm run build` and preview use the current source guides. Keep the release snapshot and verified hashes together when preparing a replacement.

## Stage a site with its own downloads

The public site links to GitHub Releases and doesn't need this. To make a self-contained copy of the private 0.1.0 site, set `XT_PREVIEW_APP`, `XT_PREVIEW_LINUX_ARM64` and `XT_PREVIEW_LINUX_X64` and run `npm run stage`. Include `XT_PREVIEW_APP_INTEL` when its separate notarised archive and SHA-256 are verified. Staging rejects an unverified Intel ZIP. This builds the pages and places a self-contained copy with downloads in a new `target/site-release-*` directory in the repository. Verify the files there before publishing. No upload takes place. The plain `npm run build` output remains free of binaries.

`packages.mjs` checks the SHA-256 of each archive before staging it. When preparing a new version, update the entries from the verified builds after Apple notarisation and the Linux package tests. The download cards use the release version and the measured file size. Local Linux candidate filenames lose their `-preview` suffix on the site. Their bytes and checksums stay unchanged.

## Guides

`build.mjs` selects named sections from the [CLI guide](../README.md) and [console guide](../docs/console.md). It also imports the [agent guide](../docs/agent-rules.md), [tool catalogue](../docs/toolchains.md) and the two introductions in `content/`. Each named section stops at the next Markdown heading. Add individual entries for subsections. Map internal links in `hrefs` to their public equivalents. Unpublished links render as text. Check the generated search index along with the page before publishing. Keep private pilot material out of the inputs.

## Traffic and browser checks

The model runs on the same curves as the roads. One 36-second loop spans three light cycles. The test samples every car at 50 Hz and checks spacing, departures, waits and continuity. The simulation below the junction uses fixed run durations and makes no calls to Crosstown.

With Playwright Chromium installed or `XT_TEST_CHROMIUM` pointing at a compatible binary, run `npm run browser` after the build. The test uses an ephemeral loopback port. Set `XT_TEST_SCREENSHOTS` to an existing directory to save desktop and phone views.

To update the still for reduced motion and WebGL fallback, build first, then render the opening frame with `node test/view.mjs --save`. Review `src/junction.webp`, rebuild and rerun the tests. The fonts, signal artwork and scene are served locally. The build puts dependency notices in `dist/assets/credits.txt`.
