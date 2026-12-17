# Large named artifacts

For a large build, send the named outputs straight from the machine that built them to a private bucket. The caller receives a small manifest and can download the files later. This is optional. It works with local runs, local containers and owned workers running a matching native `xtd`, including their guest containers. CI, external job executors and rented machines do not support this setting yet.

## Configure a bucket

Choose an existing private bucket and a dedicated prefix. The service must support [Signature Version 4 query authentication](https://docs.aws.amazon.com/AmazonS3/latest/developerguide/sigv4-query-string-auth.html) and [conditional PUT with If-None-Match](https://docs.aws.amazon.com/AmazonS3/latest/API/API_PutObject.html). Use a dedicated access key with only get and put access to that prefix. Only static key pairs are supported. Set retention at the bucket. Crosstown never deletes an object, including an upload whose response was lost. Check storage and transfer costs before enabling the target.

Put just the secret access key in an owner-only regular file outside all source and output trees. Use mode `0600` and keep it out of job environments and mounts. Processes that run as the same OS user may still be able to read this file. Use only trusted jobs on that account.

Add a store to the caller's `targets.toml`. A store can serve more than one target.

~~~toml
[artifact_stores.builds]
endpoint = "https://objects.example.org/team-bucket/builds"
region = "us-east-1"
access_key_id = "EXAMPLE"
secret_file = "~/.config/xt/builds.key"
threshold_bytes = 33554432
expires_secs = 3600

[targets.builder]
kind = "local"
slots = 1
artifact_store = "builds"
~~~

- `endpoint` is the exact HTTPS bucket URL, optionally with a prefix. Use simple path components containing letters, numbers, dots, underscores or hyphens. Omit the trailing slash. Virtual-hosted bucket URLs work too. Plain HTTP is accepted only on `127.0.0.1` with an explicit port for fixtures. Requests go directly to this endpoint without proxying or following redirects.
- `threshold_bytes` defaults to 32 MiB. Choose zero to store every named artifact or up to 128 MiB. When the sum of named file sizes reaches the threshold, all the named files go into one uncompressed ZIP. The upper limit is 128 files and 1 GiB per run. Repeating a file under another name counts it again.
- `expires_secs` sets the upload URL lifetime from preparation after admission. Allow enough time for setup, execution and packaging. The default is one hour and the range is 60 seconds to seven days. Each transfer has a two-minute timeout. Read URLs are generated on demand and last at most five minutes.

For an owned worker, also put the exact endpoint on its own line in `artifact-stores` under the worker's `work_dir`. Each accepted prefix needs a separate line. For example, the file for this store would contain

~~~text
https://objects.example.org/team-bucket/builds
~~~

The worker checks the list before starting a command with named artifacts. The client also checks key access at preparation time, even for a run that eventually produces small files. Keep the allowlist under the worker operator's control. A process with write access to the worker directory can change it. The worker receives permission to create only `RUN.zip` under this prefix. The issued URL does not grant read access. Treat that URL as sensitive until it expires.

## Collect and retrieve

~~~sh
xt run -t builder --artifact 'bundle=dist/**' -- make build
xt results RUN
xt record RUN
xt artifact RUN bundle --out ./exported
~~~

Replace `RUN` with the run ID. For a sharded command, use the relevant child ID from `xt results GROUP`.

Below the threshold, files arrive under the usual output directory. Above it or at the threshold, the run record contains `results.object` with the store name, unsigned location, ZIP size and SHA-256. Each file remains listed in `results.artifacts` with its own size and digest. Inside the ZIP its path is `artifacts/NAME/PATH`. The console shows the location alongside the file list. `--fetch` still returns ordinary files directly. A fetched file that is also a named artifact may travel twice.

The first `xt artifact` call checks access to the run, compares the manifest with its signed record and checks that the configured store still points at the same location. It downloads the entire ZIP, verifies its digest and checks every member before publishing a private cache in the run directory. Allow disk space for both the ZIP and its extracted files. Later calls recheck the requested files in the cache. With no `--out` the command prints the local directory. An export requires a new destination.

A failed upload is a collection error. A successful command then returns 125 and a failing command keeps its original exit. Crosstown does not resend the output inline or repeat the command. If retrieval fails, fix the connection or key and repeat `xt artifact`. A matching signature and digest establish that the bytes agree with the recorded result. You still need to trust the machine that produced them.

## Offline checks

[Integration tests](../tests/artifact_store.rs) use disposable keys, a loopback HTTP fixture and local processes standing in for SSH. Run the larger transfer separately with `cargo test --locked --test artifact_store beyond_inline_limit -- --ignored`. These checks do not exercise a live provider's bucket policy, TLS setup or retention.
