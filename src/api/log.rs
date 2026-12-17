//! Follow the append-only log already owned by xt. Opening or dropping a
//! reader never attaches a terminal, signals a run or starts another command.
use super::{Server, data, error, response};
use crate::{identity, kind, signals, state::State};
use anyhow::{Result, ensure};
use serde_json::json;
use std::{
    io::{Read, Seek, SeekFrom, Write},
    net::TcpStream,
    os::unix::fs::MetadataExt,
    thread,
    time::Duration,
};

fn live(state: &State, id: &str) -> Result<bool> {
    ensure!(!state.run_dir(id).is_symlink(), "invalid run directory");
    let meta = state.read_meta(id)?;
    identity::agent::check_run(state, &meta)?;
    Ok(meta.is_live() && state.owner_alive(id))
}

fn output(stream: &mut TcpStream, offset: u64, bytes: &[u8], reset: bool, done: bool) -> Result<()> {
    let frame = json!({"offset":offset, "data":kind::base64_encode(bytes), "reset":reset, "done":done});
    write!(stream, "event: log\ndata: {frame}\n\n")?;
    Ok(())
}

impl Server {
    pub(super) fn follow_log(&self, mut socket: TcpStream, id: &str, cursor: Option<u64>) -> Result<()> {
        if !super::valid_run(id) {
            return error(&mut socket, "404 Not Found");
        }
        let Some(state) = &self.state else {
            let Some(row) = data::example(id) else { return error(&mut socket, "404 Not Found") };
            response(&mut socket, "200 OK", "text/event-stream", None)?;
            return output(&mut socket, 0, row["log"].as_str().unwrap_or("").as_bytes(), true, true);
        };
        let Ok(mut running) = live(state, id) else { return error(&mut socket, "404 Not Found") };
        response(&mut socket, "200 OK", "text/event-stream", None)?;
        let mut previous = None;
        let mut pos = cursor;
        let mut buf = vec![0u8; data::LOG_BYTES as usize];
        let mut idle = 0;
        let mut initial = true;
        while !signals::stopping() {
            // Reopen through the same regular-file guard as the detail view.
            // A queued job need not have created a log yet.
            let mut file = data::file(&state.log_path(id));
            let meta = file.as_ref().map(|f| f.metadata()).transpose()?;
            let identity = meta.as_ref().map(|m| (m.dev(), m.ino()));
            let end = meta.map_or(0, |m| m.len());
            let start = end.saturating_sub(data::LOG_BYTES);
            // Bound the initial replay. A fast writer may append several
            // frames between polls. Drain every byte while connected.
            let mut reset =
                pos.is_none_or(|p| p > end || (initial && p < start)) || previous.is_some() && previous != identity;
            let mut offset = if reset { start } else { pos.unwrap_or(0) };
            if initial || offset < end || reset || !running {
                if let Some(f) = file.as_mut() {
                    f.seek(SeekFrom::Start(offset))?;
                }
                loop {
                    if signals::stopping() {
                        return Ok(());
                    }
                    let n = (end - offset).min(data::LOG_BYTES) as usize;
                    if let Some(f) = file.as_mut() {
                        f.read_exact(&mut buf[..n])?;
                    }
                    let next = offset + n as u64;
                    output(&mut socket, offset, &buf[..n], reset, !running && next == end)?;
                    if next == end {
                        break;
                    }
                    offset = next;
                    reset = false;
                }
                initial = false;
                idle = 0;
            } else {
                idle += 1;
                if idle >= 4 {
                    socket.write_all(b": waiting\n\n")?;
                    idle = 0;
                }
            }
            if !running {
                break;
            }
            pos = Some(end);
            previous = identity;
            thread::sleep(Duration::from_millis(250));
            // Check before the next read so the last frame includes output
            // written just before completion, even when the owner has exited.
            running = live(state, id)?;
        }
        Ok(())
    }
}

// Searches are reads. Use a JSON body to keep private literals out of URLs.
pub(super) fn search_id(path: &str) -> Option<&str> {
    path.strip_prefix("/v1/runs/")?.strip_suffix("/log/search").filter(|id| super::valid_run(id))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Search {
    search: String,
    #[serde(default)]
    from: u64,
    end: Option<u64>,
    #[serde(default)]
    ignore_case: bool,
    #[serde(default = "default_limit")]
    limit: usize,
}

const fn default_limit() -> usize {
    24
}

impl Server {
    pub(super) fn search_log(&self, socket: &mut TcpStream, id: &str, body: &[u8]) -> Result<()> {
        let Ok(query) = serde_json::from_slice::<Search>(body) else {
            return error(socket, "400 Bad Request");
        };
        if !crate::logs::valid_literal(&query.search) || !(1..=default_limit()).contains(&query.limit) {
            return error(socket, "400 Bad Request");
        }
        let result = if let Some(state) = &self.state {
            if live(state, id).is_err() {
                return error(socket, "404 Not Found");
            }
            let Some(file) = data::file(&state.log_path(id)) else {
                return error(socket, "404 Not Found");
            };
            query.scan(file)
        } else {
            let Some(row) = data::example(id) else { return error(socket, "404 Not Found") };
            query.scan(std::io::Cursor::new(row["log"].as_str().unwrap_or("").as_bytes()))
        };
        match result {
            Ok(Some(page)) => response(socket, "200 OK", "application/json", Some(&page.to_string())),
            Ok(None) => error(socket, "409 Conflict"),
            Err(_) => error(socket, "503 Service Unavailable"),
        }
    }
}

impl Search {
    fn scan(self, mut input: impl Read + Seek) -> Result<Option<serde_json::Value>> {
        const PAGE: u64 = 1024 * 1024;
        const CONTEXT: u64 = 768;
        let size = input.seek(SeekFrom::End(0))?;
        let end = self.end.unwrap_or(size);
        if self.from > end || end > size {
            return Ok(None);
        }
        // Freeze the end across requests even if more output is arriving.
        // Own match starts in [from, stop), reading past stop for split hits.
        let stop = end.min(self.from.saturating_add(PAGE));
        let start = self.from.saturating_sub(CONTEXT);
        let mut needle = self.search.into_bytes();
        let last = end.min(stop.saturating_add(needle.len() as u64 + CONTEXT));
        let mut bytes = vec![0; (last - start) as usize];
        input.seek(SeekFrom::Start(start))?;
        input.read_exact(&mut bytes)?;
        let folded;
        let source = if self.ignore_case {
            needle.make_ascii_lowercase();
            folded = bytes.to_ascii_lowercase();
            &folded
        } else {
            &bytes
        };
        let mut hits = Vec::new();
        let mut next = stop;
        let base = (self.from - start) as usize;
        for index in memchr::memmem::find_iter(&source[base..], &needle) {
            let at = base + index;
            let offset = start + at as u64;
            if offset >= stop {
                break;
            }
            let after = at + needle.len();
            let left = &bytes[at.saturating_sub(CONTEXT as usize)..at];
            let right = &bytes[after..bytes.len().min(after + CONTEXT as usize)];
            // Include one adjacent line on each side. Preserve the exact
            // original match even if context contains binary or invalid UTF-8.
            let lo = memchr::memrchr_iter(b'\n', left).nth(1).map_or(0, |i| i + 1);
            let hi = memchr::memchr_iter(b'\n', right).nth(1).unwrap_or(right.len());
            hits.push(json!({"offset":offset,
                "before":String::from_utf8_lossy(&left[lo..]),
                "matched":String::from_utf8_lossy(&bytes[at..after]),
                "after":String::from_utf8_lossy(&right[..hi])}));
            next = stop.max(start + after as u64);
            if hits.len() == self.limit {
                next = start + after as u64;
                break;
            }
        }
        Ok(Some(json!({"end":end, "next":(next < end).then_some(next), "hits":hits})))
    }
}
