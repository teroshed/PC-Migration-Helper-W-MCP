//! One running copy per data folder. Two copies on the same scan databases keep
//! each other from checkpointing them: the write-ahead logs grow without bound
//! and a normal exit waits forever. A second launch on the same data folder
//! brings the first copy's window to the front and quits.
use std::{fs::File, os::windows::fs::OpenOptionsExt, path::Path, time::Duration};
use windows_sys::Win32::{
    Foundation::{CloseHandle, WAIT_OBJECT_0},
    System::Threading::{CreateEventW, OpenEventW, SetEvent, WaitForSingleObject, EVENT_MODIFY_STATE, INFINITE},
    UI::WindowsAndMessaging::{AllowSetForegroundWindow, MessageBoxW, ASFW_ANY, MB_ICONINFORMATION, MB_ICONERROR, MB_OK, MB_RETRYCANCEL, IDRETRY},
};

use std::sync::atomic::{AtomicBool, Ordering};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, WPARAM},
    UI::{Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
        WindowsAndMessaging::{WM_CLOSE, WM_NCDESTROY}},
};

// Each process owns exactly one main window. The native close message can arrive
// before WebView2 registers its first JavaScript listener, even for a hidden HWND.
static CLOSE_LISTENER_READY: AtomicBool = AtomicBool::new(false);

pub(crate) fn close_listener_ready() -> bool { CLOSE_LISTENER_READY.load(Ordering::Acquire) }

pub(crate) fn set_close_listener_ready(ready: bool) { CLOSE_LISTENER_READY.store(ready, Ordering::Release); }

/// WebView2 can pump the thread's message queue inside WebviewWindowBuilder::build,
/// after the HWND exists and before build returns it to us for subclassing. Cover
/// that interval with a thread-local hook, scoped to this process's named window.
pub(crate) struct WindowCreationGuard(windows_sys::Win32::UI::WindowsAndMessaging::HHOOK);

impl WindowCreationGuard {
    pub(crate) fn install() -> Result<Self, String> {
        use windows_sys::Win32::{System::Threading::GetCurrentThreadId,
            UI::WindowsAndMessaging::{SetWindowsHookExW, WH_GETMESSAGE}};
        let hook = unsafe { SetWindowsHookExW(WH_GETMESSAGE, Some(guard_creation_message),
            std::ptr::null_mut(), GetCurrentThreadId()) };
        if hook.is_null() { return Err(format!("Could not protect the starting window: {}", std::io::Error::last_os_error())); }
        Ok(Self(hook))
    }
}

impl Drop for WindowCreationGuard {
    fn drop(&mut self) {
        unsafe { windows_sys::Win32::UI::WindowsAndMessaging::UnhookWindowsHookEx(self.0); }
    }
}

unsafe extern "system" fn guard_creation_message(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    use windows_sys::Win32::UI::WindowsAndMessaging::{CallNextHookEx, GetWindowTextW, MSG,
        PM_REMOVE, SC_CLOSE, WM_NULL, WM_SYSCOMMAND};
    if code >= 0 && wparam == PM_REMOVE as usize && lparam != 0 && !close_listener_ready() {
        let m = &mut *(lparam as *mut MSG);
        if m.message == WM_CLOSE || (m.message == WM_SYSCOMMAND && m.wParam & 0xfff0 == SC_CLOSE as usize) {
            let mut title = [0u16; 80];
            let length = GetWindowTextW(m.hwnd, title.as_mut_ptr(), title.len() as i32);
            let title = String::from_utf16_lossy(&title[..length as usize]);
            if title == "PC Migration Helper" || title == "PC Migration Helper — Test fixture" {
                m.message = WM_NULL;
            }
        }
    }
    CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam)
}

pub(crate) fn guard_starting_window(window: &tauri::WebviewWindow) -> Result<(), String> {
    let handle = window.hwnd().map_err(crate::store::error)?;
    if unsafe { SetWindowSubclass(handle.0, Some(guard_starting_close), 1, 0) } == 0 {
        return Err("Windows could not attach the startup close handler.".into());
    }
    Ok(())
}

unsafe extern "system" fn guard_starting_close(hwnd: HWND, message: u32, wparam: WPARAM,
    lparam: LPARAM, id: usize, _data: usize) -> LRESULT {
    if message == WM_CLOSE && !close_listener_ready() { return 0; }
    if message == WM_NCDESTROY { RemoveWindowSubclass(hwnd, Some(guard_starting_close), id); }
    DefSubclassProc(hwnd, message, wparam, lparam)
}

const LOCK_FILE: &str = "app-instance.lock";
const SHARING_VIOLATION: i32 = 32;

/// Held for the life of the process. Windows releases the lock when the process
/// ends, also after a crash or a forced stop.
pub struct Instance {
    _lock: File,
    show_event: std::sync::Arc<ShowEvent>,
}

pub enum Claim {
    Owner(Instance),
    /// Another running copy holds this data folder.
    Taken,
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

fn event_name(runtime: &Path) -> Vec<u16> {
    let folder = runtime.to_string_lossy().to_lowercase();
    let key = crate::store::hash(folder.trim_end_matches('\\').as_bytes());
    wide(&format!("Local\\MigrationMaster-show-{}", &key[..32]))
}

/// Claim `runtime` (the folder holding the scan databases) for this process.
pub fn claim(runtime: &Path) -> Result<Claim, String> {
    std::fs::create_dir_all(runtime).map_err(crate::store::error)?;
    let opened = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .open(runtime.join(LOCK_FILE));
    match opened {
        Ok(lock) => {
            let name = event_name(runtime);
            // Auto-reset: each signal shows the window once. A null handle only
            // means a second launch cannot bring this window forward.
            let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, name.as_ptr()) };
            Ok(Claim::Owner(Instance { _lock: lock, show_event: std::sync::Arc::new(ShowEvent(event as usize)) }))
        }
        Err(problem) if problem.raw_os_error() == Some(SHARING_VIOLATION) => Ok(Claim::Taken),
        Err(problem) => Err(format!("Cannot claim the data folder {}: {problem}", runtime.display())),
    }
}

struct ShowEvent(usize);

impl Drop for ShowEvent {
    fn drop(&mut self) {
        if self.0 != 0 {
            unsafe { CloseHandle(self.0 as _) };
        }
    }
}

impl Instance {
    /// Run `show` each time a later launch asks for this window.
    pub fn listen(&self, show: impl Fn() + Send + 'static) {
        let event = self.show_event.clone();
        if event.0 == 0 {
            return;
        }
        let _ = std::thread::Builder::new()
            .name("migration-instance-show".into())
            .spawn(move || loop {
                if unsafe { WaitForSingleObject(event.0 as _, INFINITE) } != WAIT_OBJECT_0 {
                    return;
                }
                show();
            });
    }
}

/// Ask the copy that holds `runtime` to show its window. False when it never
/// answered, for example an older build without this signal.
pub fn signal_owner(runtime: &Path) -> bool {
    let name = event_name(runtime);
    // The owner creates the signal right after taking the lock; allow for a
    // launch that lost that race by a moment.
    for _ in 0..50 {
        let event = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr()) };
        if !event.is_null() {
            // Let the owner take the foreground instead of only flashing.
            unsafe { AllowSetForegroundWindow(ASFW_ANY) };
            let sent = unsafe { SetEvent(event) } != 0;
            unsafe { CloseHandle(event) };
            return sent;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

pub fn startup_notice(problem: &str) {
    let caption = wide("PC Migration Helper could not start");
    let text = wide(problem);
    unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), caption.as_ptr(), MB_OK | MB_ICONERROR) };
}

pub fn retry_startup(problem: &str) -> bool {
    let caption = wide("PC Migration Helper could not open its data");
    let text = wide(&format!("{problem}\n\nIf another copy is open, close it normally and choose Retry. For a damaged database, choose Cancel and preserve the database and its WAL together before recovery."));
    unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), caption.as_ptr(), MB_RETRYCANCEL | MB_ICONERROR) == IDRETRY }
}

/// Shown only when the running copy could not be asked to come forward.
pub fn already_open_notice(runtime: &Path) {
    let text = wide(&format!(
        "PC Migration Helper is already running for this data folder:\n{}\n\nUse its window or its icon in the notification area. Only one copy can use a data folder at a time.",
        runtime.display()
    ));
    let caption = wide("PC Migration Helper");
    unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), caption.as_ptr(), MB_OK | MB_ICONINFORMATION) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn a_second_claim_on_the_same_folder_is_refused_and_signals_the_first() {
        let root = std::env::temp_dir().join(format!("mm-instance-{}-{}", std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()));
        let runtime = root.join("runtime");
        let Claim::Owner(owner) = claim(&runtime).unwrap() else { panic!("first claim refused") };
        let (shown, seen) = mpsc::channel();
        owner.listen(move || { let _ = shown.send(()); });
        assert!(matches!(claim(&runtime).unwrap(), Claim::Taken));
        // Same folder written differently is still the same folder.
        let spelled = std::path::PathBuf::from(runtime.to_string_lossy().to_uppercase());
        assert!(matches!(claim(&spelled).unwrap(), Claim::Taken));
        assert!(signal_owner(&spelled));
        seen.recv_timeout(Duration::from_secs(5)).expect("owner was not asked to show its window");
        // A different data folder (a test fixture) is independent.
        let Claim::Owner(other) = claim(&root.join("fixture-runtime")).unwrap() else { panic!("separate folder refused") };
        drop(other);
        drop(owner);
        let Claim::Owner(again) = claim(&runtime).unwrap() else { panic!("released folder still taken") };
        drop(again);
        let _ = std::fs::remove_dir_all(root);
    }
}
