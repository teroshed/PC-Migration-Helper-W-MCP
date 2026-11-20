//! One running copy per data folder. Two copies on the same scan databases keep
//! each other from checkpointing them: the write-ahead logs grow without bound
//! and a normal exit waits forever. A second launch on the same data folder
//! brings the first copy's window to the front and quits.
use std::{fs::File, os::windows::fs::OpenOptionsExt, path::Path, time::Duration};
use windows_sys::Win32::{
    Foundation::{CloseHandle, WAIT_OBJECT_0},
    System::Threading::{CreateEventW, OpenEventW, SetEvent, WaitForSingleObject, EVENT_MODIFY_STATE, INFINITE},
    UI::WindowsAndMessaging::{AllowSetForegroundWindow, MessageBoxW, ASFW_ANY, MB_ICONINFORMATION, MB_OK},
};

const LOCK_FILE: &str = "app-instance.lock";
const SHARING_VIOLATION: i32 = 32;

/// Held for the life of the process. Windows releases the lock when the process
/// ends, also after a crash or a forced stop.
pub struct Instance {
    _lock: File,
    show_event: usize,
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
            Ok(Claim::Owner(Instance { _lock: lock, show_event: event as usize }))
        }
        Err(problem) if problem.raw_os_error() == Some(SHARING_VIOLATION) => Ok(Claim::Taken),
        Err(problem) => Err(format!("Cannot claim the data folder {}: {problem}", runtime.display())),
    }
}

impl Instance {
    /// Run `show` each time a later launch asks for this window.
    pub fn listen(&self, show: impl Fn() + Send + 'static) {
        let event = self.show_event;
        if event == 0 {
            return;
        }
        let _ = std::thread::Builder::new()
            .name("migration-instance-show".into())
            .spawn(move || loop {
                if unsafe { WaitForSingleObject(event as _, INFINITE) } != WAIT_OBJECT_0 {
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
