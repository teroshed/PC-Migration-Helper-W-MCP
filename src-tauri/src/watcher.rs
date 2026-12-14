//! Windows directory notifications are change hints pending an audit/hash pass.
//! No enumeration loop or content reads are performed by the watcher.
use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    os::windows::{
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, SyncSender, TrySendError},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{
        ERROR_IO_PENDING, ERROR_NOTIFY_ENUM_DIR, ERROR_OPERATION_ABORTED, WAIT_FAILED,
        WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    Storage::FileSystem::{
        ReadDirectoryChangesW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_ATTRIBUTES,
        FILE_NOTIFY_CHANGE_CREATION, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
        FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE,
    },
    System::{
        Threading::{CreateEventW, ResetEvent, SetEvent, WaitForMultipleObjects, WaitForSingleObject, INFINITE},
        IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
    },
};

const BUFFER_BYTES: usize = 64 * 1024;
const CHANNEL_CAPACITY: usize = 256;
const MAX_PENDING_PATHS: usize = 1024;
const DEBOUNCE: Duration = Duration::from_secs(1);

// Stream-specific filters from the Windows file-system notification protocol.
// Directory last-write notifications alone do not reliably identify stream changes.
const FILE_NOTIFY_CHANGE_STREAMS: u32 = 0x0200 | 0x0400 | 0x0800;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeKind {
    Created,
    Removed,
    Modified,
    RenamedFrom,
    RenamedTo,
    Multiple,
}
impl ChangeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Removed => "removed",
            Self::Modified => "modified",
            Self::RenamedFrom => "renamed-from",
            Self::RenamedTo => "renamed-to",
            Self::Multiple => "multiple",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WatchEvent {
    Changed {
        root: String,
        path: String,
        kind: ChangeKind,
    },
    RescanRequired {
        root: String,
        reason: String,
    },
    Unavailable {
        root: String,
        reason: String,
    },
}

struct RootSignals {
    root: String,
    overflow: AtomicBool,
    unavailable: Mutex<Option<String>>,
    sequence: AtomicU64,
    continuous: AtomicBool,
    active: AtomicBool,
    completion: Mutex<Option<Arc<OwnedHandle>>>,
}
impl RootSignals {
    fn new(root: String) -> Self {
        Self { root, overflow: AtomicBool::new(false), unavailable: Mutex::new(None),
            sequence: AtomicU64::new(0), continuous: AtomicBool::new(true),
            active: AtomicBool::new(false), completion: Mutex::new(None) }
    }
}
enum Message {
    Changed {
        root: usize,
        path: String,
        kind: ChangeKind,
    },
    Rescan {
        root: usize,
        reason: String,
    },
}
#[derive(Clone)]
struct Exclusion {
    value: String,
    prefix: bool,
}

pub struct WatchHandle {
    stop: Arc<OwnedHandle>,
    stopped: Arc<AtomicBool>,
    dispatcher_stopped: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
    dispatcher: Option<JoinHandle<()>>,
    tracking: Arc<Vec<RootSignals>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EvidencePosition {
    pub(crate) sequence: u64,
    pub(crate) continuous: bool,
}

impl WatchHandle {
    /// Read the kernel reader's position, not the debounced UI event queue.
    /// A signaled completion is unsettled even before its reader processes it.
    pub(crate) fn evidence_position(&self, index: usize) -> Option<EvidencePosition> {
        let root = self.tracking.get(index)?;
        let sequence = root.sequence.load(Ordering::SeqCst);
        let settled = root.completion.lock().ok()?.as_ref().is_some_and(|handle| {
            unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) == WAIT_TIMEOUT }
        });
        let continuous = settled && root.active.load(Ordering::SeqCst)
            && root.continuous.load(Ordering::SeqCst) && !self.stopped.load(Ordering::SeqCst)
            && root.sequence.load(Ordering::SeqCst) == sequence;
        Some(EvidencePosition { sequence, continuous })
    }
    pub fn request_stop(&self) {
        if !self.stopped.swap(true, Ordering::SeqCst) {
            unsafe { SetEvent(self.stop.as_raw_handle()) };
        }
    }

    /// Drain queued events only after all directory readers have stopped.
    /// Unlike Drop, this does not wait for an operating-system or database call.
    pub fn stop_finished(&self) -> bool {
        self.request_stop();
        if self.threads.iter().any(|thread| !thread.is_finished()) {
            return false;
        }
        self.dispatcher_stopped.store(true, Ordering::SeqCst);
        self.dispatcher.as_ref().is_none_or(JoinHandle::is_finished)
    }
}
impl Drop for WatchHandle {
    fn drop(&mut self) {
        self.request_stop();
        for handle in self.threads.drain(..) {
            let _ = handle.join();
        }
        self.dispatcher_stopped.store(true, Ordering::SeqCst);
        if let Some(handle) = self.dispatcher.take() {
            let _ = handle.join();
        }
    }
}

fn event() -> Result<OwnedHandle, String> {
    let handle = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
    if handle.is_null() {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}
fn normalized(path: &str) -> Result<String, String> {
    crate::filesystem::normalize(path)
}
fn under(path: &str, root: &str) -> bool {
    crate::filesystem::under(path, root)
}
fn exclusions(paths: Vec<String>) -> Result<Vec<Exclusion>, String> {
    paths
        .into_iter()
        .map(|path| {
            let prefix = path.ends_with('*');
            let path = if prefix {
                &path[..path.len() - 1]
            } else {
                &path
            };
            if path.contains('*') || path.contains('?') {
                return Err(
                    "Watcher exclusions support exact paths or a trailing * prefix only".into(),
                );
            }
            let value = if prefix {
                // A prefix is not itself a filesystem path: journal.* intentionally
                // leaves a trailing dot. Validate its parent/segments with a safe suffix.
                const SENTINEL: &str = "__watch_prefix_sentinel__";
                let validated = normalized(&format!("{path}{SENTINEL}"))?;
                validated
                    .strip_suffix(SENTINEL)
                    .ok_or("Invalid watcher exclusion prefix")?
                    .to_string()
            } else {
                normalized(path)?
            };
            Ok(Exclusion {
                value: value.to_lowercase(),
                prefix,
            })
        })
        .collect()
}
fn excluded(path: &str, exclusions: &[Exclusion]) -> bool {
    let path = path.to_lowercase();
    exclusions.iter().any(|rule| {
        if rule.prefix {
            path.starts_with(&rule.value)
        } else {
            under(&path, &rule.value)
        }
    })
}
fn open_directory(root: &str) -> Result<File, String> {
    // OPEN_REPARSE_POINT protects the final component only. Reject linked
    // ancestors before opening a nested fixture/review root as well.
    if !ancestors_safe(root, &root[..3])? {
        return Err("The watcher root has a reparse ancestor; its target is not followed".into());
    }
    let file = OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_OVERLAPPED,
        )
        .open(root)
        .map_err(|e| e.to_string())?;
    let metadata = file.metadata().map_err(|e| e.to_string())?;
    if !metadata.is_dir() || crate::filesystem::reparse(&metadata) {
        return Err(
            "The watcher root must be a real directory; a reparse root is not followed".into(),
        );
    }
    Ok(file)
}

/// `callback` must return promptly: record pending changes/gaps and queue expensive hashing elsewhere.
/// Exclusions are exact paths/subtrees, or an explicit trailing-* prefix (e.g. data-file artifacts).
pub fn start(
    roots: Vec<String>,
    excluded_paths: Vec<String>,
    callback: Arc<dyn Fn(WatchEvent) + Send + Sync>,
) -> Result<WatchHandle, String> {
    start_batched(roots, excluded_paths, Arc::new(move |events| {
        for event in events { callback(event); }
    }))
}

pub fn start_batched(
    roots: Vec<String>,
    excluded_paths: Vec<String>,
    callback: Arc<dyn Fn(Vec<WatchEvent>) + Send + Sync>,
) -> Result<WatchHandle, String> {
    start_filtered(roots, excluded_paths, callback, None)
}

pub(crate) type PathFilter = Arc<dyn Fn(&str) -> bool + Send + Sync>;

pub(crate) fn start_filtered(
    roots: Vec<String>,
    excluded_paths: Vec<String>,
    callback: Arc<dyn Fn(Vec<WatchEvent>) + Send + Sync>,
    relevant: Option<PathFilter>,
) -> Result<WatchHandle, String> {
    if roots.is_empty() || roots.len() > 32 {
        return Err("Configure between 1 and 32 watcher roots".into());
    }
    let roots = roots
        .into_iter()
        .map(|root| normalized(&root))
        .collect::<Result<Vec<_>, _>>()?;
    let exclusions = Arc::new(exclusions(excluded_paths)?);
    let signals: Arc<Vec<RootSignals>> = Arc::new(
        roots
            .iter()
            .map(|root| RootSignals::new(root.clone()))
            .collect(),
    );
    let stop = Arc::new(event()?);
    let stopped = Arc::new(AtomicBool::new(false));
    let dispatcher_stopped = Arc::new(AtomicBool::new(false));
    let (sender, receiver) = mpsc::sync_channel(CHANNEL_CAPACITY);
    let dispatch_signals = signals.clone();
    let dispatch_finished = dispatcher_stopped.clone();
    let dispatcher = thread::Builder::new().name("migration-watch-events".into()).spawn(move || {
        let mut pending: HashMap<(usize,String),ChangeKind> = HashMap::new();
        let mut gaps: HashMap<usize,String> = HashMap::new();
        let mut last_flush = Instant::now();
        loop {
            let mut disconnected=false;
            let incoming=if dispatch_finished.load(Ordering::SeqCst){
                match receiver.try_recv(){
                    Ok(message)=>Ok(message),
                    Err(mpsc::TryRecvError::Empty|mpsc::TryRecvError::Disconnected)=>Err(mpsc::RecvTimeoutError::Disconnected),
                }
            }else{receiver.recv_timeout(Duration::from_millis(100))};
            match incoming {
                Ok(Message::Changed { root, path, kind }) => {
                    if pending.len() >= MAX_PENDING_PATHS && !pending.contains_key(&(root,path.clone())) {
                        dispatch_signals[root].overflow.store(true, Ordering::Relaxed);
                    } else {
                        pending.entry((root,path)).and_modify(|old| { if *old != kind { *old=ChangeKind::Multiple; } }).or_insert(kind);
                    }
                },
                Ok(Message::Rescan { root, reason }) => { gaps.insert(root,reason); },
                Err(mpsc::RecvTimeoutError::Timeout) => {},
                Err(mpsc::RecvTimeoutError::Disconnected) => {disconnected=true;},
            }
            // Drop first joins readers, then drains this bounded queue. A separate
            // stop flag also covers startup failure while a local sender still exists.
            let finishing = disconnected;
            if last_flush.elapsed() >= DEBOUNCE || finishing {
                let mut batch = Vec::new();
                for (index, signal) in dispatch_signals.iter().enumerate() {
                    if signal.overflow.swap(false,Ordering::SeqCst) {
                        gaps.insert(index,"Directory notification events were dropped or exceeded the coalescing budget; rescan required to restore coverage".into());
                    }
                    if let Ok(mut unavailable) = signal.unavailable.lock() {
                        if let Some(reason) = unavailable.take() { batch.push(WatchEvent::Unavailable { root:signal.root.clone(),reason }); }
                    }
                }
                for (root,reason) in gaps.drain() {
                    pending.retain(|(index,_),_| *index != root);
                    batch.push(WatchEvent::RescanRequired { root:dispatch_signals[root].root.clone(),reason });
                }
                for ((root,path),kind) in pending.drain() {
                    batch.push(WatchEvent::Changed { root:dispatch_signals[root].root.clone(),path,kind });
                }
                if !batch.is_empty() { callback(batch); }
                last_flush=Instant::now();
                if finishing { break; }
            }
        }
    }).map_err(|e|e.to_string())?;
    let mut handle = WatchHandle {
        stop: stop.clone(),
        stopped: stopped.clone(),
        dispatcher_stopped,
        threads: Vec::new(),
        dispatcher: Some(dispatcher),
        tracking: signals.clone(),
    };
    for (index, root) in roots.into_iter().enumerate() {
        if excluded(&root, &exclusions) {
            continue;
        }
        let directory = match open_directory(&root) {
            Ok(file) => file,
            Err(error) => {
                *signals[index]
                    .unavailable
                    .lock()
                    .map_err(|e| e.to_string())? = Some(format!("Cannot monitor {root}: {error}"));
                continue;
            }
        };
        let completion = Arc::new(event()?);
        *signals[index].completion.lock().map_err(|e| e.to_string())? = Some(completion.clone());
        let (ready_sender, ready_receiver) = mpsc::sync_channel(1);
        let worker_stop = stop.clone();
        let worker_stopped = stopped.clone();
        let worker_signals = signals.clone();
        let worker_exclusions = exclusions.clone();
        let worker_filter = relevant.clone();
        let worker_sender = sender.clone();
        let worker = thread::Builder::new()
            .name(format!("migration-watch-{index}"))
            .spawn(move || {
                watch_directory(
                    index,
                    root,
                    directory,
                    completion,
                    worker_stop,
                    worker_stopped,
                    worker_sender,
                    worker_signals,
                    worker_exclusions,
                    worker_filter,
                    ready_sender,
                );
            })
            .map_err(|e| e.to_string())?;
        handle.threads.push(worker);
        if ready_receiver.recv_timeout(Duration::from_secs(2)).is_err() {
            signals[index].overflow.store(true, Ordering::SeqCst);
            signals[index].continuous.store(false, Ordering::SeqCst);
        }
    }
    Ok(handle)
}

fn mark_rescan(
    sender: &SyncSender<Message>,
    signals: &[RootSignals],
    root: usize,
    reason: impl Into<String>,
) {
    signals[root].continuous.store(false, Ordering::SeqCst);
    signals[root].sequence.fetch_add(1, Ordering::SeqCst);
    if sender
        .try_send(Message::Rescan {
            root,
            reason: reason.into(),
        })
        .is_err()
    {
        signals[root].overflow.store(true, Ordering::SeqCst);
    }
}
fn send_change(
    sender: &SyncSender<Message>,
    signals: &[RootSignals],
    root: usize,
    path: String,
    kind: ChangeKind,
) {
    signals[root].sequence.fetch_add(1, Ordering::SeqCst);
    if let Err(TrySendError::Full(_)) = sender.try_send(Message::Changed { root, path, kind }) {
        signals[root].overflow.store(true, Ordering::SeqCst);
        signals[root].continuous.store(false, Ordering::SeqCst);
    }
}
fn cancel_and_drain(directory: &File, operation: &mut OVERLAPPED) {
    unsafe {
        CancelIoEx(directory.as_raw_handle(), operation);
        let mut transferred = 0;
        // Buffer and OVERLAPPED remain alive until the kernel completes cancellation.
        GetOverlappedResult(directory.as_raw_handle(), operation, &mut transferred, 1);
    }
}

#[allow(clippy::too_many_arguments)]
fn watch_directory(
    index: usize,
    root: String,
    directory: File,
    completion: Arc<OwnedHandle>,
    stop: Arc<OwnedHandle>,
    stopped: Arc<AtomicBool>,
    sender: SyncSender<Message>,
    signals: Arc<Vec<RootSignals>>,
    exclusions: Arc<Vec<Exclusion>>,
    relevant: Option<PathFilter>,
    ready: SyncSender<()>,
) {
    // u32 allocation ensures the DWORD alignment required by ReadDirectoryChangesW.
    let mut buffer = vec![0u32; BUFFER_BYTES / 4];
    let mut first = true;
    while !stopped.load(Ordering::SeqCst) {
        signals[index].active.store(false, Ordering::SeqCst);
        let mut operation: OVERLAPPED = unsafe { std::mem::zeroed() };
        operation.hEvent = completion.as_raw_handle();
        unsafe {
            ResetEvent(completion.as_raw_handle());
        }
        let result = unsafe {
            ReadDirectoryChangesW(
                directory.as_raw_handle(),
                buffer.as_mut_ptr().cast(),
                BUFFER_BYTES as u32,
                1,
                FILE_NOTIFY_CHANGE_FILE_NAME
                    | FILE_NOTIFY_CHANGE_DIR_NAME
                    | FILE_NOTIFY_CHANGE_SIZE
                    | FILE_NOTIFY_CHANGE_LAST_WRITE
                    | FILE_NOTIFY_CHANGE_CREATION
                    | FILE_NOTIFY_CHANGE_ATTRIBUTES
                    | FILE_NOTIFY_CHANGE_STREAMS,
                std::ptr::null_mut(),
                &mut operation,
                None,
            )
        };
        if result == 0
            && std::io::Error::last_os_error().raw_os_error() != Some(ERROR_IO_PENDING as i32)
        {
            if let Ok(mut error) = signals[index].unavailable.lock() {
                *error = Some(format!(
                    "Directory monitoring stopped: {}",
                    std::io::Error::last_os_error()
                ));
            }
            let _ = ready.try_send(());
            break;
        }
        signals[index].active.store(true, Ordering::SeqCst);
        if first {
            let _ = ready.try_send(());
            first = false;
        }
        let waits = [stop.as_raw_handle(), completion.as_raw_handle()];
        let outcome = unsafe { WaitForMultipleObjects(2, waits.as_ptr(), 0, INFINITE) };
        signals[index].active.store(false, Ordering::SeqCst);
        if outcome == WAIT_OBJECT_0 || stopped.load(Ordering::SeqCst) {
            cancel_and_drain(&directory, &mut operation);
            break;
        }
        if outcome == WAIT_FAILED || outcome != WAIT_OBJECT_0 + 1 {
            cancel_and_drain(&directory, &mut operation);
            if let Ok(mut error) = signals[index].unavailable.lock() {
                *error = Some(
                    "Directory notification wait failed; monitoring coverage is unavailable".into(),
                );
            }
            break;
        }
        let mut transferred = 0;
        let complete = unsafe {
            GetOverlappedResult(directory.as_raw_handle(), &operation, &mut transferred, 0)
        };
        if complete == 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_OPERATION_ABORTED as i32)
                && stopped.load(Ordering::SeqCst)
            {
                break;
            }
            if error.raw_os_error() == Some(ERROR_NOTIFY_ENUM_DIR as i32) {
                mark_rescan(
                    &sender,
                    &signals,
                    index,
                    "Windows directory notification buffer overflowed; a rescan is required",
                );
                continue;
            }
            if let Ok(mut problem) = signals[index].unavailable.lock() {
                *problem = Some(format!("Directory monitoring failed: {error}"));
            }
            break;
        }
        if transferred == 0 {
            mark_rescan(
                &sender,
                &signals,
                index,
                "Windows discarded directory notifications; a rescan is required",
            );
            continue;
        }
        if transferred as usize > BUFFER_BYTES {
            mark_rescan(
                &sender,
                &signals,
                index,
                "Windows returned an invalid notification size; a rescan is required",
            );
            continue;
        }
        let bytes = unsafe {
            std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), transferred as usize)
        };
        match parse_notifications(bytes) {
            Ok(events) => {
                for (relative, kind) in events {
                    let path = Path::new(&root)
                        .join(relative)
                        .to_string_lossy()
                        .to_string();
                    let path = match normalized(&path) {
                        Ok(path) if under(&path, &root) => path,
                        _ => {
                            mark_rescan(
                                &sender,
                                &signals,
                                index,
                                "An unrepresentable notification path requires a rescan",
                            );
                            continue;
                        }
                    };
                    if excluded(&path, &exclusions) || relevant.as_ref().is_some_and(|keep| !keep(&path)) {
                        continue;
                    }
                    match ancestors_safe(&path, &root) {
                        Ok(true) if directory_metadata_only(&path, kind) => {}
                        Ok(true) => send_change(&sender, &signals, index, path, kind),
                        Ok(false) => {} // Linked targets are outside the no-follow watcher scope.
                        Err(reason) => mark_rescan(&sender, &signals, index, reason),
                    }
                }
            }
            Err(reason) => mark_rescan(&sender, &signals, index, reason),
        }
    }
    signals[index].active.store(false, Ordering::SeqCst);
}

/// A "modified" notification for a directory reports only its own entry metadata
/// (timestamps or attributes). Adding, removing or renaming a child also moves the
/// directory's last-write time, but each of those is reported for the child itself.
/// NTFS raises such a notification (LAST_WRITE and LAST_ACCESS filters) when a
/// directory is first opened after its contents changed, as it refreshes the copy of
/// the directory's times held in its parent's index; so the app's own first listing
/// of a folder produced it. These events carry no source change and are not passed on.
/// Created, removed and renamed directories, and every file event, still are.
fn directory_metadata_only(path: &str, kind: ChangeKind) -> bool {
    kind == ChangeKind::Modified
        && fs::symlink_metadata(path)
            .is_ok_and(|metadata| metadata.is_dir() && !crate::filesystem::reparse(&metadata))
}

fn ancestors_safe(path: &str, root: &str) -> Result<bool, String> {
    let mut ancestors = Vec::new();
    let mut current = Path::new(path).parent();
    while let Some(parent) = current {
        let text = parent.to_string_lossy();
        if !under(&text, root) {
            break;
        }
        ancestors.push(parent);
        current = parent.parent();
    }
    // Inspect from the root outward. Probing a deeper path first could resolve
    // an earlier junction before that reparse ancestor has been rejected.
    for parent in ancestors.into_iter().rev() {
        match fs::symlink_metadata(parent) {
            Ok(metadata) if crate::filesystem::reparse(&metadata) => return Ok(false),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(format!(
                    "Cannot establish notification coverage at {}: {e}; rescan required",
                    parent.display()
                ))
            }
        }
    }
    Ok(true)
}
fn parse_notifications(bytes: &[u8]) -> Result<Vec<(String, ChangeKind)>, String> {
    let mut offset = 0usize;
    let mut result = Vec::new();
    loop {
        let header = bytes
            .get(offset..offset + 12)
            .ok_or("Truncated directory notification; rescan required")?;
        let read =
            |start| u32::from_le_bytes(header[start..start + 4].try_into().unwrap()) as usize;
        let next = read(0);
        let action = read(4);
        let name_bytes = read(8);
        if name_bytes % 2 != 0 {
            return Err("Invalid Unicode notification; rescan required".into());
        }
        let name = bytes
            .get(offset + 12..offset + 12 + name_bytes)
            .ok_or("Truncated directory filename; rescan required")?;
        let wide = name
            .chunks_exact(2)
            .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
            .collect::<Vec<_>>();
        let name = String::from_utf16(&wide)
            .map_err(|_| "Unrepresentable Unicode notification; rescan required")?;
        let (name, kind) = match action {
            1 => (name.as_str(), ChangeKind::Created),
            2 => (name.as_str(), ChangeKind::Removed),
            3 => (name.as_str(), ChangeKind::Modified),
            4 => (name.as_str(), ChangeKind::RenamedFrom),
            5 => (name.as_str(), ChangeKind::RenamedTo),
            // Stream notifications carry "owner:stream". Report the owning
            // entry rather than an unsupported path containing a colon. Do not
            // classify this as a directory's ordinary metadata-only write.
            6..=8 => {
                let (owner, _) = name.split_once(':')
                    .filter(|(_, stream)| !stream.is_empty() && !stream.contains(['\\', '/', '\0']))
                    .ok_or("Invalid named stream notification; rescan required")?;
                (owner, ChangeKind::Multiple)
            }
            _ => return Err("Unknown directory notification action; rescan required".into()),
        };
        if name.is_empty()
            || name.starts_with(['\\', '/'])
            || name.contains([':', '\0'])
            || name
                .split(['\\', '/'])
                .any(|part| part == ".." || part == ".")
        {
            return Err("Invalid relative notification path; rescan required".into());
        }
        result.push((name.to_owned(), kind));
        if next == 0 {
            break;
        }
        if next < 12 + name_bytes || next % 4 != 0 || offset.checked_add(next).is_none() {
            return Err("Invalid directory notification chain; rescan required".into());
        }
        offset += next;
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture(label: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "migration-watcher-{label}-{}",
            crate::tests::unique_id()
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }
    #[test]
    fn real_changes_are_coalesced_exclusions_hold_and_stop_cancels_pending_io() {
        let root = fixture("native");
        let ignored = root.join("runtime");
        fs::create_dir(&ignored).unwrap();
        let events = Arc::new(Mutex::new(Vec::new()));
        let received = events.clone();
        let watcher = start(
            vec![root.to_string_lossy().into()],
            vec![
                ignored.to_string_lossy().into(),
                root.join("journal.*").to_string_lossy().into(),
            ],
            Arc::new(move |event| received.lock().unwrap().push(event)),
        )
        .unwrap();
        let file = root.join("changed.txt");
        fs::write(&file, b"created").unwrap();
        fs::write(&file, b"modified").unwrap();
        fs::write(ignored.join("cache.txt"), b"ignored").unwrap();
        fs::write(root.join("journal.tmp-test"), b"ignored").unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        while Instant::now() < until
            && !events
                .lock()
                .unwrap()
                .iter()
                .any(|e| matches!(e,WatchEvent::Changed{path,..}if path.ends_with("changed.txt")))
        {
            thread::sleep(Duration::from_millis(50));
        }
        let captured = events.lock().unwrap().clone();
        assert!(
            captured
                .iter()
                .any(|e| matches!(e,WatchEvent::Changed{path,..}if path.ends_with("changed.txt"))),
            "{captured:?}"
        );
        assert!(!captured.iter().any(|e|matches!(e,WatchEvent::Changed{path,..}if path.contains("cache.txt")||path.contains("journal.tmp-test"))));
        fs::remove_file(&file).unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        while Instant::now()<until && !events.lock().unwrap().iter().any(|e|matches!(e,WatchEvent::Changed{path,kind:ChangeKind::Removed,..}if path.ends_with("changed.txt"))){thread::sleep(Duration::from_millis(50));}
        assert!(events.lock().unwrap().iter().any(|e| matches!(
            e,
            WatchEvent::Changed {
                kind: ChangeKind::Removed,
                ..
            }
        )));
        let started = Instant::now();
        drop(watcher);
        assert!(started.elapsed() < Duration::from_secs(2));
    }
    #[test]
    fn native_named_stream_events_report_the_owning_directory_and_file() {
        let root = fixture("named-streams");
        let directory = root.join("Work");
        let file = root.join("file.txt");
        fs::create_dir(&directory).unwrap();
        fs::write(&file, b"primary").unwrap();
        let events = Arc::new(Mutex::new(Vec::new()));
        let received = events.clone();
        let watcher = start(
            vec![root.to_string_lossy().into()], Vec::new(),
            Arc::new(move |event| received.lock().unwrap().push(event)),
        ).unwrap();
        for path in [&directory, &file] {
            fs::write(format!("{}:Notes", path.display()), b"named stream").unwrap();
        }
        let until = Instant::now() + Duration::from_secs(5);
        let both_seen = |events: &[WatchEvent]| [&directory, &file].iter().all(|owner| {
            events.iter().any(|event| matches!(event,
                WatchEvent::Changed { path, kind: ChangeKind::Multiple, .. }
                    if path.eq_ignore_ascii_case(&owner.to_string_lossy())))
        });
        while Instant::now() < until && !both_seen(&events.lock().unwrap()) {
            thread::sleep(Duration::from_millis(25));
        }
        let captured = events.lock().unwrap().clone();
        assert!(both_seen(&captured), "{captured:?}");
        assert!(!captured.iter().any(|event| matches!(event, WatchEvent::RescanRequired { .. })), "{captured:?}");
        assert!(watcher.evidence_position(0).is_some_and(|position| position.continuous && position.sequence >= 2));
    }

    #[test]
    fn parser_and_prefix_rules_reject_ambiguous_paths_and_signal_gaps() {
        let mut valid = Vec::new();
        let name = "nested\\item.txt"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>();
        valid.extend_from_slice(&0u32.to_le_bytes());
        valid.extend_from_slice(&3u32.to_le_bytes());
        valid.extend_from_slice(&(name.len() as u32).to_le_bytes());
        valid.extend_from_slice(&name);
        assert_eq!(
            parse_notifications(&valid).unwrap(),
            vec![("nested\\item.txt".into(), ChangeKind::Modified)]
        );
        assert!(parse_notifications(&valid[..13]).is_err());
        let rules =
            exclusions(vec![r"E:\app\runtime".into(), r"E:\data\journal.*".into()]).unwrap();
        assert!(excluded(r"E:\app\runtime\cache.sqlite", &rules));
        assert!(!excluded(r"E:\app\runtime-other\file", &rules));
        assert!(excluded(r"E:\data\journal.tmp-1", &rules));
        assert!(!excluded(r"E:\data\journal-other.json", &rules));
    }
    #[test]
    fn only_a_directorys_own_metadata_change_is_dropped() {
        let root = fixture("metadata-only");
        let file = root.join("file.txt");
        fs::write(&file, b"bytes").unwrap();
        let text = |p: &Path| p.to_string_lossy().to_string();
        assert!(directory_metadata_only(&text(&root), ChangeKind::Modified));
        for kind in [ChangeKind::Created, ChangeKind::Removed, ChangeKind::RenamedFrom,
            ChangeKind::RenamedTo, ChangeKind::Multiple] {
            assert!(!directory_metadata_only(&text(&root), kind), "{kind:?}");
        }
        assert!(!directory_metadata_only(&text(&file), ChangeKind::Modified));
        assert!(!directory_metadata_only(&text(&root.join("gone")), ChangeKind::Modified));
    }

    #[test]
    fn a_first_listing_of_a_folder_is_not_a_change_but_real_changes_are() {
        let root = fixture("first-listing");
        let package = root.join("Backed").join("node_modules").join("pkg");
        fs::create_dir_all(&package).unwrap();
        fs::write(package.join("index.js"), b"module.exports = 1;").unwrap();
        let kept = root.join("Backed").join("kept.txt");
        fs::write(&kept, b"kept").unwrap();
        let events = Arc::new(Mutex::new(Vec::new()));
        let received = events.clone();
        let watcher = start(vec![root.to_string_lossy().into()], Vec::new(),
            Arc::new(move |event| received.lock().unwrap().push(event))).unwrap();
        thread::sleep(Duration::from_millis(1500));
        events.lock().unwrap().clear();
        // The first listing of folders created before monitoring started: NTFS refreshes
        // their parent-index entries and notifies LAST_WRITE for each opened folder.
        for item in fs::read_dir(&package).unwrap() {
            item.unwrap();
        }
        thread::sleep(Duration::from_millis(1600));
        let captured = events.lock().unwrap().clone();
        assert!(!captured.iter().any(|e| matches!(e, WatchEvent::Changed { .. })), "{captured:?}");

        let expect = |label: &str, wanted: &dyn Fn(&WatchEvent) -> bool| {
            let until = Instant::now() + Duration::from_secs(5);
            while Instant::now() < until && !events.lock().unwrap().iter().any(|e| wanted(e)) {
                thread::sleep(Duration::from_millis(50));
            }
            let captured = events.lock().unwrap().clone();
            assert!(captured.iter().any(|e| wanted(e)), "{label}: {captured:?}");
        };
        fs::write(&kept, b"edited bytes").unwrap();
        expect("modified file", &|e| matches!(e, WatchEvent::Changed { path, .. } if path.ends_with("kept.txt")));
        let added = root.join("Backed").join("added.txt");
        fs::write(&added, b"new").unwrap();
        expect("added file", &|e| matches!(e, WatchEvent::Changed { path, .. } if path.ends_with("added.txt")));
        fs::rename(&added, root.join("Backed").join("renamed.txt")).unwrap();
        expect("renamed file", &|e| matches!(e, WatchEvent::Changed { path, .. } if path.ends_with("renamed.txt")));
        fs::remove_file(root.join("Backed").join("renamed.txt")).unwrap();
        expect("removed file", &|e| matches!(e, WatchEvent::Changed { path, kind: ChangeKind::Removed | ChangeKind::Multiple, .. } if path.ends_with("renamed.txt")));
        fs::create_dir(root.join("Backed").join("new-folder")).unwrap();
        expect("added folder", &|e| matches!(e, WatchEvent::Changed { path, .. } if path.ends_with("new-folder")));
        drop(watcher);
    }

    #[test]
    fn unavailable_root_is_reported_without_blocking_shutdown() {
        let root = fixture("unavailable").join("missing");
        let events = Arc::new(Mutex::new(Vec::new()));
        let received = events.clone();
        let watcher = start(
            vec![root.to_string_lossy().into()],
            Vec::new(),
            Arc::new(move |e| received.lock().unwrap().push(e)),
        )
        .unwrap();
        drop(watcher);
        assert!(events
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, WatchEvent::Unavailable { .. })));
    }

    #[test]
    fn a_full_bounded_channel_sets_a_durable_rescan_signal() {
        let signals = vec![RootSignals::new(r"E:\fixture".into())];
        let (sender, _receiver) = mpsc::sync_channel(1);
        send_change(
            &sender,
            &signals,
            0,
            r"E:\fixture\one.txt".into(),
            ChangeKind::Modified,
        );
        assert!(!signals[0].overflow.load(Ordering::SeqCst));
        send_change(
            &sender,
            &signals,
            0,
            r"E:\fixture\two.txt".into(),
            ChangeKind::Modified,
        );
        assert!(signals[0].overflow.load(Ordering::SeqCst));
        assert!(!signals[0].continuous.load(Ordering::SeqCst));
        assert_eq!(signals[0].sequence.load(Ordering::SeqCst), 2);
        signals[0].overflow.store(false, Ordering::SeqCst);
        mark_rescan(&sender, &signals, 0, "Kernel notification buffer overflow");
        assert!(signals[0].overflow.load(Ordering::SeqCst));
    }
}
