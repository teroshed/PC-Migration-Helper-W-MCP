//! After an unwatched interval the Windows last-write time can be restored by an
//! ordinary program. NTFS also records a change time. Read that field in directory
//! batches, only for asserted sources that actually need a recheck.
use std::{fs::OpenOptions, mem::{offset_of, size_of}, os::windows::{fs::OpenOptionsExt, io::AsRawHandle}, path::Path};
use windows_sys::Win32::{Foundation::ERROR_NO_MORE_FILES, Storage::FileSystem::*};

pub(super) fn cutoff(utc: &str) -> Option<i64> {
    let at = chrono::DateTime::parse_from_rfc3339(utc).ok()?;
    at.timestamp().checked_add(11_644_473_600)?.checked_mul(10_000_000)?
        .checked_add(i64::from(at.timestamp_subsec_nanos() / 100))
}

fn open(path: &Path, directory: bool) -> Option<std::fs::File> {
    let access = FILE_READ_ATTRIBUTES | if directory { FILE_LIST_DIRECTORY } else { 0 };
    OpenOptions::new().access_mode(access)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS).open(path).ok()
}

fn ntfs(file: &std::fs::File) -> bool {
    let mut name = [0u16; 32];
    let null = std::ptr::null_mut();
    let ok = unsafe { GetVolumeInformationByHandleW(file.as_raw_handle(), null, 0,
        std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), name.as_mut_ptr(), name.len() as u32) };
    ok != 0 && name[..5] == [78, 84, 70, 83, 0]
}

fn change_time(file: &std::fs::File) -> Option<i64> {
    let mut info = FILE_BASIC_INFO::default();
    let ok = unsafe { GetFileInformationByHandleEx(file.as_raw_handle(), FileBasicInfo,
        (&mut info as *mut FILE_BASIC_INFO).cast(), size_of::<FILE_BASIC_INFO>() as u32) };
    (ok != 0 && info.ChangeTime > 0).then_some(info.ChangeTime)
}

pub(crate) fn file_change_time(path: &Path) -> Option<i64> {
    let file = open(path, false)?;
    if !ntfs(&file) { return None; }
    change_time(&file)
}

pub(super) fn directory_unchanged(path: &Path, cutoff: i64, cancel: &std::sync::atomic::AtomicBool) -> bool {
    let Some(file) = open(path, true) else { return false };
    if !ntfs(&file) || change_time(&file).is_none_or(|time| time > cutoff) { return false; }
    let mut buffer = vec![0u64; 8192];
    while !cancel.load(std::sync::atomic::Ordering::Relaxed) {
        let size = buffer.len() * size_of::<u64>();
        let ok = unsafe { GetFileInformationByHandleEx(file.as_raw_handle(), FileIdBothDirectoryInfo,
            buffer.as_mut_ptr().cast(), size as u32) };
        if ok == 0 {
            return std::io::Error::last_os_error().raw_os_error() == Some(ERROR_NO_MORE_FILES as i32);
        }
        let bytes = unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), size) };
        if !page_unchanged(bytes, cutoff) { return false; }
    }
    false
}

fn page_unchanged(mut record: &[u8], cutoff: i64) -> bool {
    // The last record may end right after its variable-length name, before the
    // padding of the C struct. Read only documented fields inside the buffer.
    fn field<const N: usize>(row: &[u8], offset: usize) -> Option<[u8; N]> {
        row.get(offset..offset + N)?.try_into().ok()
    }
    loop {
        let Some(next) = field(record, offset_of!(FILE_ID_BOTH_DIR_INFO, NextEntryOffset)).map(u32::from_le_bytes) else { return false };
        let Some(length) = field(record, offset_of!(FILE_ID_BOTH_DIR_INFO, FileNameLength)).map(u32::from_le_bytes) else { return false };
        let Some(time) = field(record, offset_of!(FILE_ID_BOTH_DIR_INFO, ChangeTime)).map(i64::from_le_bytes) else { return false };
        let name_at = offset_of!(FILE_ID_BOTH_DIR_INFO, FileName);
        let end = name_at + length as usize;
        let Some(name) = record.get(name_at..end) else { return false };
        if name.is_empty() || name.len() % 2 != 0 { return false; }
        if name != b".\0" && name != b".\0.\0" && (time <= 0 || time > cutoff) { return false; }
        if next == 0 { return true; }
        if (next as usize) < end { return false; }
        let Some(rest) = record.get(next as usize..) else { return false };
        record = rest;
    }
}
