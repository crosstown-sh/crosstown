# Sending work to the local console

Start `xt ui --submit` in the directory that should supply commands and snapshots. Open the private loopback link printed by `xt`. The directory appears in **New work**. A command on an existing lease inherits that lease's working directory.

**Treat a submission link like a shell logged in as you.** Anyone with the link can execute programs, read files and use credentials available to those programs. Never put the link in a shared log or give it to an agent. Use [scoped agent keys and MCP](../README.md#connecting-an-mcp-client) for agents. Keep a read-only console in a separate process if you need to share activity locally.

The default console and demo have no submission rights. `--controls` and `--approvals` enable their own HTTP actions. Neither grants execution. With `--submit` the link holder already has shell access, so withholding those other buttons cannot isolate that person from the CLI. Ending the console invalidates its link. Commands, leases and sessions keep their ordinary lifetimes.

## In the browser

- Choose **New work** and enter a shell command, target and optional comma-separated requirements such as `pool=west, sdk>=16.2`. Automatic placement can send eligible source to other machines. Use an explicit local target to keep a run here.
- With **Automatic** placement and matching VM images, **If an owner reclaims a VM** defaults to stopping. Only choose **Retry once on another compatible VM** for a repeatable command. Changing to a specific target clears this choice. See [owner handback](installed-worker.md#retry-after-an-owner-reclaims-a-vm).
- Select an explicit external executor with [provider secrets](external-executors.md#provider-secrets) to see the names it accepts. Checked names marked **every run** are defaults. [Check any optional names](images/provider-secrets-phone.png) for this command. Switching targets clears the selection. The request carries only names, and includes `cap:provider_secrets` to require provider-side resolution.
- Under **Source**, choose [**Selected files**](images/selected-files-phone.png) to run on a copy of [specific inputs](../README.md#running-with-selected-files). Enter one relative path, directory or glob per line. Check for matches that Git ignores. **Owned machines only** is the default. [**Eligible providers too**](images/selected-files.png) allows these inputs on a provider that accepts uncommitted work. Spending controls still apply.
- Choose [**No source transfer**](../README.md#running-without-source-transfer) for a command, lease or terminal that needs only what the machine already has. Local commands use the directory shown. Worker files can persist between commands and be seen by later users of that slot.
- To reserve a slot, choose **Reserve a slot**. Select an owned target with `multi_exec`. On the lease card, **Run here** uses the reserved directory. **Release slot** stops any remaining command and frees the slot.
- To start an interactive process, choose **Start a terminal session** and enter a command such as `bash -i`. Select **Attach** on its lease card. **Detach** or Ctrl-] leaves the process running. **End session** stops it. The terminal also accepts `xt attach LEASE_ID` on the same computer.
- On an owned worker advertising `cap:sessions` and `cap:ports`, use [**Forward TCP ports**](images/session-ports.png) to reach a development server. Enter `8080:3000, 9000` to reach the worker’s ports 3000 and 9000 on this machine’s ports 8080 and 9000. Changing the target clears the field. The lease card shows active mappings. Both ends use IPv4 loopback. Other local processes can connect, even while you are detached. End the session to close the ports.
- To invite a paired computer, select an explicit direct worker under **Target**. [**Terminal access**](images/terminal-share.png) starts at **Private**. Compare the full key with `xt device status` on the other computer. The invited computer must have worker access and can read output and type commands. Changing workers clears the selection. If trust changes while you are reviewing the invitation, review access again before submitting. Follow the [handoff guide](direct-worker.md#share-a-terminal-with-another-device) on the receiving computer.
- One keyboard can attach at a time. Wait for **Connected** before typing. After a clean detach the tab remembers one screen in memory and usually reads only the missed output when you reattach. A fresh page rebuilds the screen from the beginning of the run log, which can take time for long sessions. Closing the dialog during recovery leaves the command running. The [browser terminal](images/mobile-terminal.png) handles shell input, bracketed paste, cursor movement, resizing, basic colours and alternate screens. It groups combining marks and joined emoji, and uses two columns for common wide characters. Ambiguous characters use one column. Fonts and the remote program may disagree on widths. The originating client records up to 65,536 window changes alongside the log. A paired worker can [restore changes from invited keyboards](direct-worker.md#share-a-terminal-with-another-device). Older runs without a size history and sessions that reach the recording limit may need a redraw. The browser limits the grid to 200 rows and 500 columns. For applications needing full terminal emulation, attach from a native terminal.
- Terminal output, including any echoed input, is saved with the run. Other users with access to that state or its activity console can read it. Losing a connection leaves the process running. Check what the program received before typing again.

## Submitting over HTTP

The [OpenAPI contract](local-api.json) lists the operations and message fields. Every API call requires the bearer token from the fragment of the private link. Use the exact printed host and port. POST requests also require the exact console origin, including `http://` and the port. Send a single `Content-Length`. JSON calls require `Content-Type: application/json`. The maximum body is 64 KiB. There are no cookies, redirects or cross-origin grants.

For each intended operation generate a random 128-bit key as 32 lowercase hexadecimal digits. Keep this key until the operation has settled. The key identifies a request in one state directory. The bearer token authorises access to that directory.

A client with the link in memory can submit the following request. This example uses the local target `here`. The command array has several elements, so each argument is passed separately. A one-element array is a shell line.

```json
{
  "operation": "run",
  "arguments": {
    "target": "here",
    "command": ["cargo", "test", "--lib"],
    "need": ["trust:own"],
    "timeout": "5m"
  }
}
```

1. POST the object to `/v1/requests/{key}`. Save the key before sending. The client can receive HTTP 202 while work is in progress, or 200 with an existing or final receipt. HTTP success covers receipt delivery. Inspect `state` and `exit` for the workload outcome.
2. GET `/v1/requests/{key}` with the same bearer credential. `running` includes queue and approval waits. Once `run` is present, GET `/v1/runs/{run}` for placement, the latest log tail and results. Monitor `/v1/events` for fleet activity. For shards, the linked run is the group. Individual shard results retain their own IDs.
3. For `finished`, inspect the exit and any error. An early refusal can have no run ID. A lease or terminal ID may appear during admission. Use it only after the acquisition receipt reports exit zero. Check the live snapshot for continuing availability.
4. For `unknown`, the owner left no final receipt. Inspect the linked run, lease and provider state. A successful command can still have a pending cleanup obligation. Use `xt reconcile` to check for settlement.
5. To request cancellation, POST an empty body to `/v1/requests/{key}/cancel`. Follow the request to its final state. The work may have finished first. Release operations cannot be cancelled. To end an acquired lease or session, submit a separate `release` request.

A `run` may explicitly include `"retry_preempted":true` to allow one new attempt after a confirmed VM handback. Omit `shard`. The original request key covers both attempts. After requeueing, `run` names the latest attempt and `retry_of` names the original. Resending the same body under the same key reads the receipt. Changing consent requires a separate request. Check the original outcome first.

For `run`, `lease` or `session`, pass `"no_source":true` in `arguments` to skip source transfer. Omit `files`, `dirty` and the `project-tools` requirement. Check `run.no_source` or the lease’s `no_source` field to confirm the choice. An `exec` inherits the lease mode and cannot refresh a lease created without source.

For a `run`, pass `"files":["analyse.py","data/**/*.csv"]` inside `arguments` to select inputs from the console’s directory. The optional `"dirty":true` allows providers to receive this selection. Supplying `dirty` without `files` fails validation. In the run detail, `run.files.count` and `run.files.bytes` describe the inputs before any generated CI configuration.

The HTTP service uses the same operation arguments as the corresponding MCP tools, with a narrower spending choice for `run`. `paid` defaults to `never`, including for a named target. Use `ask` to request human approval for paid minutes. The HTTP submission endpoint rejects `always` and delayed automatic payment. Existing provider budgets and target policies still apply. This controls scheduling decisions. A program launched by the user has its own permissions.

| Operation | Required arguments | Result |
|---|---|---|
| `run` | `command` | Run or shard group ID and eventual exit |
| `lease` | Empty object allowed | Local, SSH or paired worker lease ID |
| `exec` | `lease` and `command` | Run ID on the lease. Use `sync: true` to refresh a remote checkout |
| `session` | `command` | Detached session lease ID |
| `release` | `lease` | Completion of the release attempt |

For `session`, include `port` in `arguments` to forward one or more ports. Each entry is a string with a port number or a local and remote pair. Use numbers from 1 to 65535 and a different local port for each mapping. Automatic placement will require a worker that supports forwarding.

~~~json
{"operation":"session","arguments":{"target":"studio","command":["npm","run","dev"],"port":["8080:3000"],"ttl":"2h"}}
~~~

Use the optional `share` array in `session` arguments to invite up to 32 different device public keys at launch. Omit this field for private use. The CLI and API verify membership before requesting a slot. The worker checks membership and the launch signature again. Each active lease reports the original invitation count in `invited`. The count can include a device that has since been revoked.

### Lost responses

Repeat a POST with the **same key and arguments** from the same working directory, configuration path and state directory. A matching claim returns its current receipt. A different submission under the same key returns 409. A worker records the claim before entering the scheduler. Concurrent consoles using the same state directory share this protection. The client never recreates work from an old claim.

After a disconnect or 503, look up the original key. If the console was stopped, start another `xt ui --submit` in the same context and use its new token. An early 404 can precede a delayed claim. Retry with the original key. A fresh key can run the command again. Keep the `requests` directory with the rest of the queue state to preserve this guarantee.

### Attaching a terminal

For a short tail, POST an empty body to `/v1/sessions/{lease}/attach`. This starts at most one MiB before the end of the log. Read the response as server-sent events. `attached` identifies the run, a random attachment key and the first byte offset. Each `output` message carries an offset and base64 data. Decode the bytes in order and keep a streaming decoder across frames. `ended` reports the final state and exit. `detached` confirms a requested detach. A stream that ends without either event gives no delivery guarantee.

For screen recovery, POST an empty body to `/v1/sessions/{lease}/restore`. Use the same authorisation and streaming decoder as for `attach`.

1. Read `restoring` and check the run ID. The `length` is the number of transcript bytes at the start of recovery. For `offset` zero, start a new decoder and a blank 24-row, 80-column grid.
2. Apply `output` and `geometry` in order. Each event's `offset` must match the number of transcript bytes processed. Change the local grid to `rows` by `columns` at each geometry event. Multiple resizes can share an offset. Do not forward historical resizes or answer terminal queries.
3. Wait for `attached` at `length` before enabling input. Keep the decoder, screen and any partial control sequence for live output. Send the current window size once. An interrupted recovery has no keyboard key to reuse.
4. On confirmed detach you may keep the screen, parser, decoder and byte position in memory for that run. For example, `/v1/sessions/{lease}/restore?from=1024` asks for output starting at byte 1,024. If the log is shorter or the paired worker corrects a window size before the checkpoint, recovery starts from zero. A change at the checkpoint itself is sent before new output. Discard the saved view when starting over or switching runs.

Send JSON to `/v1/terminals/{attachment}`. Start `sequence` at 1, increment by one and wait for a matching acknowledgement before sending the next message. Choose one action per message.

| Action | Example |
|---|---|
| Set the terminal size | `{"sequence":1,"action":{"rows":30,"columns":100}}` |
| Send the bytes for `ls` and Enter | `{"sequence":2,"action":{"data":"bHMN"}}` |
| Detach | `{"sequence":3,"action":{"detach":true}}` |

The data field accepts standard padded base64 for 1 to 4,096 bytes. Acknowledgement means the channel accepted the write. Detach waits for the terminal owner to confirm it processed the preceding frames. On a timeout, lost reply or sequence conflict, close the stream and reattach. Never replay uncertain keystrokes. Each new connection uses a new key.
