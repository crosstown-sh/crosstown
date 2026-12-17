//! Plain reads preserve every byte. Searches and JSON Lines use bounded
//! excerpts with exact file offsets so agents can return to the source.
use crate::{
    identity::agent,
    ops,
    signals::Signals,
    state::{RunMeta, State},
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::VecDeque,
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, Seek, SeekFrom, Write},
    os::unix::fs::{FileExt, OpenOptionsExt},
    time::Duration,
};

#[derive(clap::Args)]
#[command(group(clap::ArgGroup::new("log_query").args(["tail", "search"]).multiple(true)))]
pub(crate) struct Options {
    /// Run ID or unique prefix
    #[arg(required_unless_present = "recent", conflicts_with_all = ["recent", "target", "workspace", "first_per_run"])]
    run: Option<String>,
    /// Search or tail the newest N visible runs after filtering, newest first
    #[arg(long, requires="log_query",conflicts_with_all=["follow","from"], value_parser=clap::value_parser!(u32).range(1..=1000))]
    recent: Option<u32>,
    /// Restrict --recent to runs assigned to this target before counting them
    #[arg(short, long, requires = "recent")]
    target: Option<String>,
    /// Restrict --recent to runs with this exact workspace name
    #[arg(long, requires = "recent")]
    workspace: Option<String>,
    /// With --recent, select nonzero exits, failures, timeouts, refusals and unavailable workers
    #[arg(long, requires = "recent")]
    failed: bool,
    /// Show only the first match in each distinct saved log, plus requested context
    #[arg(long, requires_all = ["recent", "search"])]
    first_per_run: bool,
    /// Keep printing while the run goes on
    #[arg(short, long)]
    follow: bool,
    /// Start at the last N lines, before filtering. Use -n 0 -f for new output
    #[arg(long, short = 'n', conflicts_with = "from")]
    tail: Option<u64>,
    /// Resume at a byte offset, such as next from a JSON line
    #[arg(long)]
    from: Option<u64>,
    /// Find a literal string in each line
    #[arg(long, visible_alias = "grep", short = 's')]
    search: Option<String>,
    /// Match ASCII letters in either case
    #[arg(long, short = 'i', requires = "search")]
    ignore_case: bool,
    /// Include N lines before and after each match
    #[arg(long,short='C',requires="search",default_value_t=0,value_parser=clap::value_parser!(u32).range(0..=100))]
    context: u32,
    /// Stop after N matches or lines across the selected runs
    #[arg(long,value_parser=clap::value_parser!(u64).range(1..))]
    limit: Option<u64>,
    /// One JSON object per line with run, byte offsets, match flag and text
    #[arg(long)]
    json: bool,
    /// Print the placement decision and readings as JSON
    #[arg(long, conflicts_with_all=["follow","tail","from","search","json","limit","recent"])]
    placement: bool,
}

const CHUNK: usize = 16384;
const WAIT: Duration = Duration::from_millis(250);

pub(crate) fn valid_literal(text: &str) -> bool {
    !text.is_empty() && text.len() <= 4096 && !text.contains('\n')
}

fn tail(f: &File, mut end: u64, mut lines: u64) -> Result<u64> {
    if lines == 0 {
        return Ok(end);
    }
    let mut buf = [0; CHUNK];
    let size = end;
    while end > 0 {
        let n = end.min(CHUNK as u64) as usize;
        end -= n as u64;
        f.read_exact_at(&mut buf[..n], end)?;
        for i in memchr::memrchr_iter(b'\n', &buf[..n]) {
            let next = end + i as u64 + 1;
            if next == size {
                continue;
            }
            lines -= 1;
            if lines == 0 {
                return Ok(next);
            }
        }
    }
    Ok(0)
}

#[derive(Default)]
struct Line {
    offset: u64,
    next: u64,
    text: Vec<u8>,
    hit: bool,
    clipped: bool,
}

impl Line {
    fn emit(&self, out: &mut impl Write, id: &str, opts: &Options) -> Result<()> {
        let text = self.text.strip_suffix(b"\n").unwrap_or(&self.text);
        let text = String::from_utf8_lossy(text.strip_suffix(b"\r").unwrap_or(text));
        if opts.json {
            writeln!(
                out,
                "{}",
                serde_json::json!({"run":id,"offset":self.offset,"next":self.next,
                "matched":self.hit,"text":text,"truncated":self.clipped})
            )?;
        } else {
            if opts.recent.is_some() {
                write!(out, "{id} ")?;
            }
            if opts.search.is_some() {
                let marker = if self.hit { ':' } else { '-' };
                write!(out, "{}{marker} ", self.offset)?;
            }
            writeln!(out, "{text}{}", if self.clipped { " …" } else { "" })?;
        }
        Ok(())
    }
}

// The match may straddle reads or occur far beyond a line's retained prefix.
// Keep only enough overlap to detect it, then retain the matching excerpt.
fn extend(line: &mut Line, piece: &[u8], needle: &[u8], folded: bool, window: &mut Vec<u8>) -> Option<u64> {
    line.next += piece.len() as u64;
    let room = CHUNK - line.text.len();
    line.text.extend_from_slice(&piece[..piece.len().min(room)]);
    line.clipped |= piece.len() > room;
    if line.hit || needle.is_empty() {
        line.hit = true;
        return None;
    }
    window.extend_from_slice(piece);
    if folded {
        window.make_ascii_lowercase();
    }
    let index = memchr::memmem::find(&*window, needle)?;
    line.hit = true;
    let at = line.next - window.len() as u64 + index as u64;
    // Re-read only the matching excerpt, preserving the original case.
    (at + needle.len() as u64 > line.offset + CHUNK as u64).then(|| at.saturating_sub(128).max(line.offset))
}

fn show(state: &State, m: &RunMeta, o: &Options, sig: &Signals, left: &mut u64, out: &mut impl Write) -> Result<()> {
    agent::check_run(state, m)?;
    let id = &m.id;
    let active = || -> Result<bool> {
        if !o.follow || sig.stop().is_some() {
            return Ok(false);
        }
        let meta = state.read_meta(id)?;
        agent::check_run(state, &meta)?;
        Ok(meta.is_live() && state.owner_alive(id))
    };
    let mut f = loop {
        ensure!(!state.run_dir(id).is_symlink(), "invalid run directory");
        match OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(state.log_path(id)) {
            Ok(f) => {
                ensure!(f.metadata()?.is_file(), "expected a regular log file");
                break f;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                use crate::state::ShimCapture;
                if o.recent.is_none() {
                    match m.shim_capture {
                        Some(ShimCapture::Off) => bail!(
                            "run {id} has no log because shim output capture was off. A member can review future capture with xt shims capture on"
                        ),
                        Some(ShimCapture::OptedOut) => bail!("run {id} has no log because XT_NO_LOG was set"),
                        Some(ShimCapture::IncompatibleStreams) => bail!(
                            "run {id} has no log because capture needs /dev/null input and piped stdout and stderr"
                        ),
                        _ => {}
                    }
                }
                if active()? {
                    std::thread::sleep(WAIT);
                    continue;
                }
                if m.is_live() || o.recent.is_some() {
                    return Ok(());
                }
                bail!("run {id} has no log");
            }
            Err(e) => return Err(e).context("cannot open run log"),
        }
    };
    let size = f.metadata()?.len();
    let start = if let Some(n) = o.tail { tail(&f, size, n)? } else { o.from.unwrap_or(0) };
    ensure!(start <= size, "offset exceeds log size of {size} bytes");
    f.seek(SeekFrom::Start(start))?;
    let mut reader = BufReader::with_capacity(CHUNK, f);
    let mut needle = o.search.clone().unwrap_or_default().into_bytes();
    if o.ignore_case {
        needle.make_ascii_lowercase();
    }
    let mut window = Vec::new();
    let mut line = Line { offset: start, next: start, ..Default::default() };
    let mut before = VecDeque::<Line>::new();
    let mut after = 0;
    let mut matched = false;
    let raw = !o.json && o.search.is_none() && o.limit.is_none() && o.recent.is_none();
    let mut final_read = !o.follow;
    loop {
        let bytes = reader.fill_buf()?;
        if bytes.is_empty() && !final_read {
            out.flush()?;
            if active()? {
                std::thread::sleep(WAIT);
            } else {
                final_read = true;
            }
            continue;
        }
        if raw {
            if bytes.is_empty() {
                break;
            }
            out.write_all(bytes)?;
            let n = bytes.len();
            reader.consume(n);
            continue;
        }
        if bytes.is_empty() && line.next == line.offset {
            break;
        }
        let n = memchr::memchr(b'\n', bytes).map_or(bytes.len(), |i| i + 1);
        let complete = n == 0 || bytes[n - 1] == b'\n';
        if n > 0 {
            let excerpt = extend(&mut line, &bytes[..n], &needle, o.ignore_case, &mut window);
            reader.consume(n);
            if let Some(start) = excerpt {
                line.text.resize((line.next - start).min(CHUNK as u64) as usize, 0);
                reader.get_ref().read_exact_at(&mut line.text, start)?;
            }
        }
        if !complete {
            let discard = window.len().saturating_sub(needle.len().saturating_sub(1));
            window.drain(..discard);
            continue;
        }
        window.clear();
        let next = line.next;
        if line.hit && *left > 0 && !(o.first_per_run && matched) {
            matched = true;
            for prior in before.drain(..) {
                prior.emit(out, id, o)?;
            }
            line.emit(out, id, o)?;
            *left -= 1;
            after = o.context;
        } else if after > 0 {
            // Context may itself contain the literal after the limit.
            line.hit = false;
            line.emit(out, id, o)?;
            after -= 1;
        } else if o.context > 0 {
            if before.len() >= o.context as usize {
                before.pop_front();
            }
            before.push_back(line);
        }
        if (*left == 0 || (matched && o.first_per_run)) && after == 0 {
            break;
        }
        line = Line { offset: next, next, ..Default::default() };
    }
    out.flush()?;
    Ok(())
}

fn full_id(id: &str) -> bool {
    id.len() == 22 && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

// A joined caller has its own placement and exit, but the bytes and cursors
// belong to the original run. Never follow a chain or cross grant boundaries.
fn source(state: &State, caller: &RunMeta) -> Result<Option<RunMeta>> {
    let Some(id) = &caller.joined_to else { return Ok(None) };
    agent::check_run(state, caller)?;
    ensure!(full_id(id) && id != &caller.id && !state.run_dir(id).is_symlink(), "invalid shared run");
    let original = state.read_meta(id)?;
    agent::check_run(state, &original)?;
    ensure!(
        original.joined_to.is_none()
            && original.demand.principal == caller.demand.principal
            && original.workspace == caller.workspace
            && original.command == caller.command,
        "incompatible shared run"
    );
    Ok(Some(original))
}

pub(crate) fn run(state: &State, o: &Options, sig: &Signals) -> Result<i32> {
    if let Some(s) = &o.search {
        ensure!(valid_literal(s), "search requires one literal of 1 to 4096 bytes");
    }
    let mut left = o.limit.unwrap_or(u64::MAX);
    let mut out = std::io::stdout().lock();
    if let Some(n) = o.recent {
        let mut seen = std::collections::HashSet::new();
        let selected = |m: &&RunMeta| {
            (!o.failed || m.state.failed(m.exit))
                && o.target.as_ref().is_none_or(|name| m.target.as_ref() == Some(name))
                && o.workspace.as_ref().is_none_or(|name| &m.workspace == name)
        };
        for m in ops::visible_runs(state)?.iter().rev().filter(selected).take(n as usize) {
            let original = match source(state, m) {
                Ok(run) => run,
                // The original may have aged out before its last follower.
                Err(e)
                    if e.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
                {
                    continue;
                }
                Err(e) => return Err(e),
            };
            let m = original.as_ref().unwrap_or(m);
            if !seen.insert(m.id.clone()) {
                continue;
            }
            show(state, m, o, sig, &mut left, &mut out)?;
            if left == 0 || sig.stop().is_some() {
                break;
            }
        }
    } else {
        let id = o.run.as_deref().context("missing run")?;
        if o.placement {
            return ops::placement(state, id);
        }
        // Do not open every history record for the common full-ID case.
        let mut m = if full_id(id) {
            ensure!(!state.run_dir(id).is_symlink(), "invalid run directory");
            state.read_meta(id)?
        } else {
            state.find_run(id)?
        };
        // A follower may still be queued when the user starts following it.
        while o.follow
            && m.state == crate::state::RunState::Queued
            && sig.stop().is_none()
            && !state.log_path(&m.id).exists()
        {
            agent::check_run(state, &m)?;
            if !state.owner_alive(&m.id) {
                break;
            }
            std::thread::sleep(WAIT);
            m = state.read_meta(&m.id)?;
        }
        let original = source(state, &m)?;
        show(state, original.as_ref().unwrap_or(&m), o, sig, &mut left, &mut out)?;
    }
    Ok(0)
}
