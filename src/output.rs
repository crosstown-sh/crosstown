use std::{
    fs::File,
    io::{self, Read, Write},
    sync::{Arc, Mutex},
    thread::JoinHandle,
};

#[derive(Clone, Copy)]
pub enum Stream {
    Out,
    Err,
}

/// Copy a child's output to ours and to the run's log as it arrives.
pub fn tee(mut from: impl Read + Send + 'static, to: Stream, log: Arc<Mutex<File>>) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let mut buf = [0u8; 16 * 1024];
        loop {
            let n = match from.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            let chunk = &buf[..n];
            // A closed stdout (xt run ... | head) mustn't stop the log.
            let _ = match to {
                Stream::Out => {
                    let mut out = io::stdout().lock();
                    out.write_all(chunk).and_then(|_| out.flush())
                }
                Stream::Err => io::stderr().lock().write_all(chunk),
            };
            if let Ok(mut f) = log.lock() {
                let _ = f.write_all(chunk);
            }
        }
    })
}
