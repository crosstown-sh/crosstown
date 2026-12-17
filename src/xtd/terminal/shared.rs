//! Exclusive attachment to a live PTY from an independently enrolled client.
//! One channel carries keyboard frames and framed output. The original
//! follower still owns the receipt, transcript cleanup and lease settlement.
use super::*;
use crosstown::worker_queue::{Binding, SessionAccess};
use std::path::Path;

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct Session {
    owner: Binding,
    share: Vec<String>,
    lease: String,
}

impl Session {
    pub(crate) fn new(slot: &Slot, owner: &Binding, lease: &str, share: Vec<String>) -> Result<Self> {
        SessionAccess::open(&slot.work)?.launch(owner, &share)?;
        Ok(Self { owner: owner.clone(), share, lease: lease.into() })
    }

    fn active(slot: &Slot, access: &SessionAccess) -> Result<Option<Self>> {
        let dir = directory(slot);
        let bytes = match fs::read(dir.join("session")) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let session: Self = serde_json::from_slice(&bytes)?;
        if access.check(&session.owner, &session.share).is_err() {
            return Ok(None);
        }
        let owner = match OpenOptions::new().read(true).write(true).open(dir.join("live")) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        Ok((!lock(&owner)? && slot.current()?.as_ref() == Some(&slot.id)).then_some(session))
    }
}

pub(crate) fn allows(slot: &Slot, access: &SessionAccess, lease: &str) -> Result<bool> {
    Ok(Session::active(slot, access)?.is_some_and(|s| s.lease == lease))
}

pub(crate) fn sessions(root: &Path, lease: Option<&str>, size: Option<(u16, u16)>) -> Result<i32> {
    ensure!(root.is_absolute(), "absolute directory required");
    let access = SessionAccess::open(root)?;
    let mut found = Vec::new();
    // Only inspect the current slot pointers. Never enumerate old receipts.
    for number in 1..=access.slots {
        let mut slot = Slot { work: root.into(), number, workspace: String::new(), id: String::new() };
        let Some(id) = slot.current()? else { continue };
        slot.id = id;
        let Some(session) = Session::active(&slot, &access)? else { continue };
        if let Some(key) = lease {
            if key == session.lease {
                return attach(&slot, session, size);
            }
        } else {
            found.push(serde_json::json!({"id":session.lease,"slot":number,"run":slot.id}));
        }
    }
    ensure!(lease.is_none(), "session unavailable");
    println!("{}", serde_json::json!({"version":1,"sessions":found}));
    Ok(0)
}

fn monitor(slot: &Slot, session: &Session) -> impl FnMut() -> Result<()> + use<> {
    let root = slot.work.clone();
    let number = slot.number;
    let session = session.clone();
    let mut next_check = Instant::now();
    move || {
        if Instant::now() >= next_check {
            let access = SessionAccess::open(&root)?;
            ensure!(number <= access.slots, "slot no longer available");
            access.check(&session.owner, &session.share)?;
            next_check = Instant::now() + Duration::from_secs(1);
        }
        Ok(())
    }
}

fn attach(slot: &Slot, session: Session, size: Option<(u16, u16)>) -> Result<i32> {
    let dir = directory(slot);
    let guard = OpenOptions::new().write(true).create(true).truncate(false).mode(0o600).open(dir.join("attach"))?;
    ensure!(lock(&guard)?, "terminal already attached");
    ensure!(slot.current()?.as_ref() == Some(&slot.id), "inactive terminal");
    let mut log = File::open(dir.join("log"))?;
    let owner = OpenOptions::new().read(true).write(true).open(dir.join("live"))?;
    ensure!(!lock(&owner)?, "inactive terminal");
    let stream = crosstown::host_keyboard(dir.clone())?;
    // A slow reader may block the output writer. Check input separately
    // after reading a complete packet, before giving it to the PTY.
    let check_input = monitor(slot, &session);
    let mut check_output = monitor(slot, &session);
    check_output()?;
    let mut view = if let Some((rows, cols)) = size {
        Some(crosstown::restore_screen(&mut log, &dir, rows, cols, false, &mut check_output)?)
    } else {
        log.seek(SeekFrom::Start(log.metadata()?.len().saturating_sub(1 << 20)))?;
        None
    };
    check_output()?;
    let receipt = slot.dir().join(format!("receipt-{}", slot.id));
    let mut out = io::stdout().lock();
    let mut buf = [0; 16384];
    let mut gone = None;
    out.write_all(&0u16.to_be_bytes())?;
    if let Some(view) = view.as_mut() {
        for chunk in view.screen.chunks(buf.len()) {
            check_output()?;
            out.write_all(&(chunk.len() as u16).to_be_bytes())?;
            out.write_all(chunk)?;
        }
        view.screen = Vec::new();
        out.write_all(&65533u16.to_be_bytes())?;
    }
    out.flush()?;
    let input = thread::spawn(move || crosstown::forward_input(stream, check_input));
    loop {
        check_output()?;
        let done = receipt.try_exists()?;
        if !done && input.is_finished() {
            let detached = input.join().map_err(|_| anyhow::anyhow!("keyboard stopped"))??;
            if detached {
                out.write_all(&u16::MAX.to_be_bytes())?;
                out.flush()?;
            }
            return Ok(0);
        }
        let n = log.read(&mut buf)?;
        if n > 0 {
            let bytes = &buf[..n];
            let bytes = view.as_mut().map_or(bytes, |v| v.live(bytes));
            if bytes.is_empty() {
                continue;
            }
            out.write_all(&(bytes.len() as u16).to_be_bytes())?;
            out.write_all(bytes)?;
            out.flush()?;
        } else if done {
            let value: serde_json::Value = serde_json::from_slice(&fs::read(receipt)?)?;
            ensure!(
                value["run"] == slot.id && value["terminal_bytes"] == log.metadata()?.len(),
                "invalid terminal receipt"
            );
            let exit: u8 = value["exit"].as_u64().context("missing terminal exit")?.try_into()?;
            out.write_all(&(u16::MAX - 1).to_be_bytes())?;
            out.write_all(&[exit])?;
            out.flush()?;
            return Ok(0);
        } else {
            if lock(&owner)? {
                let since = gone.get_or_insert_with(Instant::now);
                ensure!(since.elapsed() < Duration::from_secs(2), "terminal lost its supervisor");
            }
            sleep(WAIT);
        }
    }
}
