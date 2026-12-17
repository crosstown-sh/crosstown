//! Reconstruct the two screens off the display. Do not send historical
//! queries, clipboard writes, window operations or bells to a real terminal.
use super::geometry;
use anyhow::{Result, ensure};
use avt::{
    Color, Parser, Terminal,
    ansi::{DecMode, Function, SgrOp},
};
use std::{
    fmt::Write as _,
    fs::File,
    io::{self, Read, Seek, Write},
    path::Path,
};

const NORMAL: &str = "\x1b[0m\x0f\x1b(B\x1b[?6l\x1b[r\x1b[4l\x1b[20l\x1b[?7h\x1b[?25h\x1b[?1l\x1b[?2004l";
pub(super) struct Reset(pub bool);

impl Drop for Reset {
    fn drop(&mut self) {
        if self.0 {
            let mut tty = io::stdout().lock();
            let _ = write!(
                tty,
                "\x18\x1b[?1049l\x1b7{NORMAL}\x1b8\x1b[0m\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b>\r\n"
            );
            let _ = tty.flush();
        }
    }
}

// Save the cursor before resetting margins, which otherwise home it.
fn start(out: &mut String) {
    out.push_str("\x1b7");
    out.push_str(NORMAL);
    out.push_str("\x1b8\x1b[0m");
    out.push_str("\r\n");
}

pub struct Recovery {
    pub screen: Vec<u8>,
    // If cutover landed inside an OSC/DCS, its payload stays private even
    // when its terminator arrives later, in another output frame.
    string: bool,
    escape: bool,
}

impl Recovery {
    pub fn live<'a>(&mut self, bytes: &'a [u8]) -> &'a [u8] {
        if !self.string {
            return bytes;
        }
        for (i, &b) in bytes.iter().enumerate() {
            if matches!(b, 7 | 24 | 26) || (self.escape && b == b'\\') {
                self.string = false;
                return &bytes[i + 1..];
            }
            self.escape = b == 27;
        }
        &[]
    }
}

/// Read one fixed prefix. The same file cursor then follows live bytes.
/// Invited devices receive the visible screens without extra scrollback.
pub fn restore_screen(
    log: &mut File,
    dir: &Path,
    rows: u16,
    cols: u16,
    history: bool,
    mut check: impl FnMut() -> Result<()>,
) -> Result<Recovery> {
    ensure!((1..=200).contains(&rows) && (1..=500).contains(&cols), "invalid screen size");
    let end = log.metadata()?.len();
    let sizes = geometry::history(&dir.join("terminal-sizes"), end).unwrap_or_default();
    let mut vt = Terminal::with_scrollback(80, 24, Some(if history { 1000 } else { 0 }))?;
    let mut buf = [0; 16384];
    let mut pending = 0;
    let mut offset = 0;
    log.rewind()?;
    for (boundary, r, c) in sizes.into_iter().chain([(end, rows, cols)]) {
        check()?;
        while offset < boundary {
            check()?;
            let n = (boundary - offset).min((buf.len() - pending) as u64) as usize;
            log.read_exact(&mut buf[pending..pending + n])?;
            offset += n as u64;
            let mut bytes = &buf[..pending + n];
            while !bytes.is_empty() {
                match std::str::from_utf8(bytes) {
                    Ok(text) => {
                        vt.feed(text);
                        bytes = &[];
                    }
                    Err(e) => {
                        let (valid, rest) = bytes.split_at(e.valid_up_to());
                        vt.feed(std::str::from_utf8(valid)?);
                        bytes = rest;
                        let Some(skip) = e.error_len() else { break };
                        vt.feed('\u{fffd}');
                        bytes = &bytes[skip..];
                    }
                }
            }
            let left = bytes.len();
            buf.copy_within(pending + n - left..pending + n, 0);
            pending = left;
        }
        let size = (usize::from(c.min(500)), usize::from(r.min(200)));
        if vt.size() != size {
            vt.resize(size.0, size.1);
        }
    }
    let mut out = String::new();
    start(&mut out);
    let primary = vt.primary_screen();
    let old = primary.all_rows().count().saturating_sub(rows.into());
    for row in primary.all_rows().take(old) {
        out.extend(row.chars().filter(|c| !c.is_control()));
        out.push_str("\r\n");
    }
    // Move all restored history into scrollback before clearing the viewport.
    for _ in 1..rows {
        out.push_str("\r\n");
    }
    out.push_str("\x1b[H\x1b[2J");
    let dump = vt.dump();
    paint(&dump, &mut out)?;
    let mut string = false;
    // avt preserves incomplete parser state at the end of its dump. A
    // numeric CSI or a UTF-8 character may span the historical/live split.
    if let Some(i) = dump.rfind(['\u{90}', '\u{98}', '\u{9b}', '\u{9c}', '\u{9d}', '\x1b']) {
        let suffix = &dump[i..];
        match suffix.chars().next().unwrap() {
            '\u{90}' | '\u{98}' | '\u{9d}' => string = true,
            '\u{9b}' if suffix[2..].bytes().all(|c| (0x20..=0x3f).contains(&c)) => {
                out.push_str("\x1b[");
                out.push_str(&suffix[2..]);
            }
            '\x1b' if suffix.len() == 1 => out.push('\x1b'),
            _ => (),
        }
    }
    let mut screen = out.into_bytes();
    if !string {
        screen.extend_from_slice(&buf[..pending]);
    }
    Ok(Recovery { screen, string, escape: false })
}

// avt's serializer targets a fresh virtual terminal. Physical terminals
// commonly lack DECRSPS, UTF-8 C1 and REP. Emit portable operations from
// the reconstructed state only, never arbitrary transcript sequences.
fn paint(dump: &str, out: &mut String) -> Result<()> {
    use Function::*;
    let mut top = 1;
    for op in Parser::new().feed(dump) {
        match op {
            Print(text) => out.extend(text.chars().filter(|c| !c.is_control())),
            Rep(n) => {
                if let Some(ch) = out.chars().next_back().filter(|c| !c.is_control()) {
                    out.extend(std::iter::repeat_n(ch, n.into()));
                }
            }
            Cr => out.push('\r'),
            Lf => out.push('\n'),
            Cup(r, c) => write!(out, "\x1b[{r};{c}H")?,
            Decsc => out.push_str("\x1b7"),
            Decrsps(p) => {
                let r = if p.origin_mode {
                    out.push_str("\x1b[?6h");
                    p.row.saturating_sub(top) + 1
                } else {
                    out.push_str("\x1b[?6l");
                    p.row
                };
                write!(out, "\x1b[{r};{}H", p.col)?;
            }
            Decstbm(r, b) => {
                top = r.max(1);
                write!(out, "\x1b[{r};{b}r")?;
            }
            Decset(ref modes) | Decrst(ref modes) => {
                let on = matches!(op, Decset(_));
                for &mode in modes.as_slice() {
                    let code = mode as u16;
                    write!(out, "\x1b[?{code}{}", if on { 'h' } else { 'l' })?;
                    if mode == DecMode::AltScreenBuffer && on {
                        out.push_str("\x1b[H\x1b[2J");
                    }
                }
            }
            Sgr(ops) => {
                for &op in ops.as_slice() {
                    style(out, op)?;
                }
            }
            Sm(modes) => {
                for &mode in modes.as_slice() {
                    write!(out, "\x1b[{}h", mode as u16)?;
                }
            }
            Gzd4(avt::Charset::Drawing) => out.push_str("\x1b(0"),
            G1d4(avt::Charset::Drawing) => out.push_str("\x1b)0"),
            So => out.push('\x0e'),
            _ => (),
        }
    }
    Ok(())
}

fn style(out: &mut String, op: SgrOp) -> std::fmt::Result {
    use SgrOp::*;
    let code = match op {
        Reset => 0,
        SetBoldIntensity => 1,
        SetFaintIntensity => 2,
        SetItalic => 3,
        SetUnderline => 4,
        SetBlink => 5,
        SetInverse => 7,
        SetStrikethrough => 9,
        ResetIntensity => 22,
        ResetItalic => 23,
        ResetUnderline => 24,
        ResetBlink => 25,
        ResetInverse => 27,
        ResetStrikethrough => 29,
        ResetForegroundColor => 39,
        ResetBackgroundColor => 49,
        SetForegroundColor(c) | SetBackgroundColor(c) => {
            let base = if matches!(op, SetForegroundColor(_)) { 38 } else { 48 };
            return match c {
                Color::Indexed(i) => write!(out, "\x1b[{base};5;{i}m"),
                Color::RGB(rgb) => write!(out, "\x1b[{base};2;{};{};{}m", rgb.r, rgb.g, rgb.b),
            };
        }
    };
    write!(out, "\x1b[{code}m")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Seek;
    fn recover(data: &[u8], sizes: &[(u64, [u8; 4])], history: bool) -> Recovery {
        let dir = tempfile::tempdir().unwrap();
        for &(offset, size) in sizes {
            geometry::record(&dir.path().join("terminal-sizes"), offset, size).unwrap();
        }
        let mut log = tempfile::tempfile().unwrap();
        log.write_all(data).unwrap();
        let view = restore_screen(&mut log, dir.path(), 24, 80, history, || Ok(())).unwrap();
        assert_eq!(log.stream_position().unwrap(), data.len() as u64);
        view
    }
    #[test]
    fn restore_styles_both_screens_and_live_modes_without_replaying_effects() {
        let mut data =
            b"my-shell\x1b[?1049h\x1b[H\x1b[?25l\x1b[?1h\x1b[?2004h\x1b[32mtitle\x1b[0m\x1b]52;c;secret\x07\x1b[6n\x1b]0;"
                .to_vec();
        data.extend(std::iter::repeat_n(b'x', 1100000));
        data.extend_from_slice(b"\x07\x1b[3;7Habcdefg");
        let view = recover(&data, &[], true);
        let s = std::str::from_utf8(&view.screen).unwrap();
        assert!(!s.contains("secret") && !s.contains("[6n") && !s.contains('\x07') && s.len() < 2048);
        let mut vt = Terminal::new(80, 24).unwrap();
        vt.feed(s);
        assert!(vt.bracketed_paste_mode() && vt.cursor_key_app_mode());
        assert!(!vt.cursor().visible);
        assert_eq!(vt.cursor().col, 13);
        assert_eq!(vt.cursor().row, 2);
        assert_eq!(vt.screen().row(0).unwrap().text().trim_end(), "title");
        assert_eq!(vt.screen().row(0).unwrap().cells()[0].pen().foreground(), Some(Color::Indexed(2)));
        assert_eq!(vt.screen().row(2).unwrap().text().trim_end(), "      abcdefg");
        vt.feed("\x1b[?1049l!");
        assert_eq!(vt.screen().row(0).unwrap().text().trim_end(), "my-shell!");
    }
    #[test]
    fn restore_keeps_unicode_and_incomplete_controls_at_the_live_boundary() {
        let mut data = vec![0; 16383];
        data.extend_from_slice("東京".as_bytes());
        data.extend_from_slice(&[0xe2, 0x82]);
        let mut bytes = recover(&data, &[], true).screen;
        bytes.push(0xac);
        let mut vt = Terminal::new(80, 24).unwrap();
        vt.feed(std::str::from_utf8(&bytes).unwrap());
        assert_eq!(vt.screen().row(0).unwrap().text().trim_end(), "東京€");
        let mut bytes = recover(b"x\x1b[3", &[], true).screen;
        bytes.extend_from_slice(b"2m!");
        assert!(bytes.ends_with(b"\x1b[32m!"));
        let mut view = recover(b"x\x1b]52;c;secret", &[], true);
        assert!(!String::from_utf8_lossy(&view.screen).contains("secret"));
        assert!(view.live(b"more-secret\x1b").is_empty());
        assert_eq!(view.live(b"\\visible"), b"visible");
        assert_eq!(view.live(b"again"), b"again");
    }
    #[test]
    fn restore_uses_recorded_dimensions_and_does_not_export_guest_scrollback() {
        let mut data = b"history-only\r\n".repeat(40);
        let off = data.len() as u64;
        data.extend_from_slice(b"\x1b[?1049h\x1b[999;999H!");
        let sizes = [(off, [0, 8, 0, 12])];
        for history in [false, true] {
            let view = recover(&data, &sizes, history);
            let text = std::str::from_utf8(&view.screen).unwrap();
            let mut vt = Terminal::new(80, 24).unwrap();
            vt.feed(text);
            assert_eq!(vt.screen().row(7).unwrap().text().trim_end(), "           !");
            assert_eq!(text.matches("history-only").count() > 24, history);
        }
    }
}
