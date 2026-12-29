//! One window for all files: a viewer.exe that is started later gives its files to the first one
//! and ends.

use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use slint::ComponentHandle;
use slint::winit_030::WinitWindowAccessor;
use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows_sys::Win32::Foundation::{
    HWND, LPARAM, LRESULT, WAIT_ABANDONED, WAIT_OBJECT_0, WPARAM,
};
use windows_sys::Win32::System::DataExchange::COPYDATASTRUCT;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::{CreateMutexW, INFINITE, WaitForSingleObject};
use windows_sys::Win32::UI::WindowsAndMessaging::*;
use windows_sys::core::w;

use crate::{App, with_app};

const CLASS: *const u16 = w!("ViewerTabs");
/// Tells our message from others that may come to the same window.
const FILES: usize = 0x5649_4557;
/// How long the first window may take to start or to answer.
const PATIENCE: Duration = Duration::from_secs(5);

static FIRST: AtomicBool = AtomicBool::new(false);

/// Returns whether this is the first viewer. If not, it becomes the first when the one before
/// it ends.
pub fn start() -> bool {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("instance".into())
        .spawn(move || {
            // SAFETY: the mutex is never closed, and this thread owns it until the process ends.
            unsafe {
                let mutex = CreateMutexW(null(), 0, w!(r"Local\ViewerTabs"));
                let owned = |status| status == WAIT_OBJECT_0 || status == WAIT_ABANDONED;
                let first = owned(WaitForSingleObject(mutex, 0));
                FIRST.store(first, Ordering::SeqCst);
                let _ = tx.send(first);
                if !first && !owned(WaitForSingleObject(mutex, INFINITE)) {
                    return;
                }
                FIRST.store(true, Ordering::SeqCst);
                listen();
            }
        })
        .expect("spawn instance thread");
    rx.recv().unwrap_or(true)
}

/// Has the first viewer open `paths`, or only come to the front if there are none. Returns
/// false if this process has to open them itself.
pub fn hand_over(paths: &[PathBuf]) -> bool {
    let mut text: Vec<u16> = Vec::new();
    for path in paths {
        text.extend(path.as_os_str().encode_wide().chain([0]));
    }
    let data = COPYDATASTRUCT {
        dwData: FILES,
        cbData: (text.len() * 2) as u32,
        lpData: text.as_ptr() as *mut _,
    };
    let until = Instant::now() + PATIENCE;
    // SAFETY: plain Win32 calls; `data` and `text` live until the message has been answered.
    unsafe {
        let first = loop {
            let window = FindWindowExW(HWND_MESSAGE, null_mut(), CLASS, null());
            if !window.is_null() {
                break window;
            }
            if FIRST.load(Ordering::SeqCst) || Instant::now() > until {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        // The user double-clicked a file, so this process may pass the foreground on.
        let mut process = 0;
        GetWindowThreadProcessId(first, &mut process);
        if process == std::process::id() {
            return false;
        }
        AllowSetForegroundWindow(process);
        let mut answer = 0;
        let data = &raw const data as LPARAM;
        let timeout = 3 * PATIENCE.as_millis() as u32;
        SendMessageTimeoutW(
            first,
            WM_COPYDATA,
            0,
            data,
            SMTO_NORMAL,
            timeout,
            &mut answer,
        );
        if answer == 0 {
            return false;
        }
        let window = answer as HWND;
        if GetForegroundWindow() != window {
            SetForegroundWindow(window);
        }
        true
    }
}

/// Waits for other processes until this one ends.
unsafe fn listen() {
    unsafe {
        let instance = GetModuleHandleW(null());
        let class = WNDCLASSW {
            lpfnWndProc: Some(on_message),
            hInstance: instance,
            lpszClassName: CLASS,
            ..std::mem::zeroed()
        };
        RegisterClassW(&class);
        CreateWindowExW(
            0,
            CLASS,
            null(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            null_mut(),
            instance,
            null(),
        );
        let mut message = std::mem::zeroed();
        while GetMessageW(&mut message, null_mut(), 0, 0) > 0 {
            DispatchMessageW(&message);
        }
    }
}

unsafe extern "system" fn on_message(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        if message == WM_COPYDATA {
            let data = &*(lparam as *const COPYDATASTRUCT);
            if data.dwData != FILES {
                return 0;
            }
            let mut text = vec![0u16; data.cbData as usize / 2];
            if !text.is_empty() {
                let bytes = text.len() * 2;
                std::ptr::copy_nonoverlapping(
                    data.lpData.cast::<u8>(),
                    text.as_mut_ptr().cast(),
                    bytes,
                );
            }
            return deliver(paths(&text)) as LRESULT;
        }
        DefWindowProcW(window, message, wparam, lparam)
    }
}

fn paths(text: &[u16]) -> Vec<PathBuf> {
    text.split(|&unit| unit == 0)
        .filter(|path| !path.is_empty())
        .map(|path| OsString::from_wide(path).into())
        .collect()
}

/// Returns the window that shows the files, or 0 if there is none: this one may be closing.
fn deliver(paths: Vec<PathBuf>) -> usize {
    // The files are opened once: here, or by the other process after a 0.
    let taken = Arc::new(AtomicBool::new(false));
    let until = Instant::now() + PATIENCE;
    let (tx, rx) = mpsc::channel();
    loop {
        let (paths, taken, tx) = (paths.clone(), taken.clone(), tx.clone());
        let sent = slint::invoke_from_event_loop(move || {
            if !taken.swap(true, Ordering::SeqCst) {
                with_app(|app| {
                    let _ = tx.send(app.open_from_outside(paths));
                });
            }
        });
        match sent {
            Ok(()) => break,
            // This process has only just started.
            Err(slint::EventLoopError::NoEventLoopProvider) if Instant::now() < until => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => return 0,
        }
    }
    drop(tx);
    match rx.recv_timeout(PATIENCE) {
        Ok(window) => window,
        Err(_) if taken.swap(true, Ordering::SeqCst) => rx.recv_timeout(PATIENCE).unwrap_or(0),
        Err(_) => 0,
    }
}

impl App {
    /// Returns the window's handle.
    fn open_from_outside(&mut self, paths: Vec<PathBuf>) -> usize {
        if !self.screen.ui.window().is_visible() {
            return 0;
        }
        self.open(paths);
        let window = self.screen.ui.window();
        window
            .with_winit_window(|window| {
                if window.is_minimized() == Some(true) {
                    window.set_minimized(false);
                }
                let Ok(RawWindowHandle::Win32(handle)) = window.window_handle().map(|h| h.as_raw())
                else {
                    return 0;
                };
                // SAFETY: the window belongs to this thread.
                unsafe { SetForegroundWindow(handle.hwnd.get() as HWND) };
                handle.hwnd.get() as usize
            })
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_arrive_as_they_were_sent() {
        let sent = [r"C:\圖片\a b.png", r"\\server\share\1.jpg"];
        let mut text = Vec::new();
        for path in sent {
            text.extend(path.encode_utf16().chain([0]));
        }
        assert_eq!(paths(&text), sent.map(PathBuf::from));
        assert!(paths(&[]).is_empty());
    }
}
