//! Run each request as a normal client with its own signal handlers and
//! lifetime. Drain both pipes even after hitting the response limit.
use crate::identity::agent;
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::{
    io::Read,
    os::unix::process::CommandExt,
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::Duration,
};

const OUTPUT: usize = 256 * 1024;
fn capture(mut pipe: impl Read) -> Result<(String, bool)> {
    let mut buf = Vec::new();
    pipe.by_ref().take(OUTPUT as u64 + 1).read_to_end(&mut buf)?;
    let truncated = buf.len() > OUTPUT;
    if truncated {
        std::io::copy(&mut pipe, &mut std::io::sink())?;
        buf.truncate(OUTPUT);
    }
    Ok((String::from_utf8_lossy(&buf).into_owned(), truncated))
}

pub fn failure(message: &str) -> Value {
    json!({"isError":true,"content":[{"type":"text","text":message}]})
}

pub fn call(args: &[String], stop: &AtomicBool) -> Result<Value> {
    let mut cmd = Command::new(std::env::current_exe()?);
    agent::client_credential(&mut cmd)?;
    if stop.load(Ordering::Acquire) {
        return Ok(failure("cancelled"));
    }
    let mut child =
        cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0).spawn()?;
    let out = child.stdout.take().context("missing stdout")?;
    let err = child.stderr.take().context("missing stderr")?;
    let stdout = thread::spawn(move || capture(out));
    let stderr = thread::spawn(move || capture(err));
    let mut cancelled = false;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if !cancelled && stop.load(Ordering::Acquire) {
            // SAFETY: only this worker can reap the child. The unreaped
            // PID cannot be reused. Let xt reconcile and release the slot.
            unsafe {
                libc::kill(child.id() as i32, libc::SIGTERM);
            }
            cancelled = true;
        }
        thread::sleep(Duration::from_millis(40));
    };
    let (stdout, out_cut) = stdout.join().map_err(|_| anyhow::anyhow!("stdout reader stopped"))??;
    let (stderr, err_cut) = stderr.join().map_err(|_| anyhow::anyhow!("stderr reader stopped"))??;
    let structured = json!({"exit":status.code(),"stdout":stdout,"stderr":stderr,
        "stdoutTruncated":out_cut,"stderrTruncated":err_cut});
    let failed = !status.success() || (out_cut && matches!(args[0].as_str(), "record" | "results" | "artifact"));
    Ok(
        json!({"isError":failed,"content":[{"type":"text","text":structured.to_string()}],"structuredContent":structured}),
    )
}
