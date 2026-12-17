//! A local interactive launch never puts the private link on a command line.
//! Keep --connect for launchers that already supply it on a pipe.
use crate::{api::Console, native, runtime::Workspace};
use anyhow::{Result, ensure};
use std::{cell::RefCell, ptr::null_mut};
use windows_sys::{
    Win32::{
        Foundation::{HWND, LPARAM, WPARAM},
        System::LibraryLoader::GetModuleHandleW,
        UI::{Controls::EM_SETLIMITTEXT, WindowsAndMessaging::*},
    },
    core::w,
};
use zeroize::Zeroizing;

const DIALOG: u16 = 101;
const LINK: i32 = 1001;
const LIMIT: usize = 160;
thread_local! {
    // DialogBoxParamW sends messages synchronously on the calling UI thread.
    static INPUT:RefCell<Option<Zeroizing<String>>> = const {RefCell::new(None)};
}

unsafe extern "system" fn handle(hwnd: HWND, msg: u32, param: WPARAM, _: LPARAM) -> isize {
    // SAFETY: hwnd is the live dialog supplied by Windows. Child IDs match
    // app.rc. No pointer to a stack buffer survives the synchronous call.
    unsafe {
        match msg {
            WM_INITDIALOG => {
                SendDlgItemMessageW(hwnd, LINK, EM_SETLIMITTEXT, LIMIT, 0);
                1
            }
            WM_COMMAND if (param & 0xffff) == IDOK as usize => {
                let mut text = Zeroizing::new([0u16; LIMIT + 1]);
                let n = GetDlgItemTextW(hwnd, LINK, text.as_mut_ptr(), text.len() as i32) as usize;
                let value = String::from_utf16(&text[..n]).ok().map(Zeroizing::new);
                INPUT.with(|slot| slot.replace(value));
                SetDlgItemTextW(hwnd, LINK, w!(""));
                EndDialog(hwnd, IDOK as isize);
                1
            }
            WM_CLOSE | WM_COMMAND if msg == WM_CLOSE || (param & 0xffff) == IDCANCEL as usize => {
                SetDlgItemTextW(hwnd, LINK, w!(""));
                EndDialog(hwnd, IDCANCEL as isize);
                1
            }
            _ => 0,
        }
    }
}

fn prompt() -> Result<Option<Console>> {
    loop {
        // SAFETY: the integer resource ID names the dialog linked into the
        // current executable. The callback and static strings stay valid.
        let answer = unsafe {
            DialogBoxParamW(
                GetModuleHandleW(std::ptr::null()),
                DIALOG as usize as *const u16,
                null_mut(),
                Some(handle),
                0,
            )
        };
        let link = INPUT.with(|slot| slot.take());
        ensure!(answer > 0, "could not open the workspace dialog");
        if answer != IDOK as isize {
            return Ok(None);
        }
        let console = link.as_ref().and_then(|s| Console::from_link(s).ok());
        drop(link);
        let message = match console {
            Some(client) if client.snapshot().is_ok() => return Ok(Some(client)),
            Some(_) => w!(
                "The workspace did not respond. Check that xt ui is still running and reachable on this computer, then use its current link."
            ),
            None => w!(
                "Paste the complete private link printed by xt ui. It must start with http://127.0.0.1: and include the key after /#."
            ),
        };
        // SAFETY: both strings are static, null-terminated UTF-16.
        if unsafe { MessageBoxW(null_mut(), message, w!("Crosstown"), MB_RETRYCANCEL | MB_ICONWARNING) } != IDRETRY {
            return Ok(None);
        }
    }
}

pub(super) fn launch() -> Result<()> {
    if let Some(console) = prompt()? {
        native::run(Workspace::connected(console), false)?;
    }
    Ok(())
}

pub(super) fn failure() {
    // Avoid including the supplied link, paths or OS diagnostics.
    // SAFETY: both strings are static, null-terminated UTF-16.
    unsafe {
        MessageBoxW(
            null_mut(),
            w!("Crosstown could not start. Launch it from a member account without agent credentials."),
            w!("Crosstown"),
            MB_OK | MB_ICONERROR,
        );
    }
}
