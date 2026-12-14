use crate::{
    copy_queue,
    filesystem::{self, Volume},
    store::error,
    AppState,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    io::Read,
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    path::Path,
};
use windows_sys::Win32::{
    Storage::FileSystem::{
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
        IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS,
    },
    System::{
        Ioctl::{DISK_EXTENT, VOLUME_DISK_EXTENTS},
        IO::DeviceIoControl,
    },
};

fn disks(root: &str) -> Result<BTreeSet<u32>, String> {
    let drive = root.strip_suffix('\\').ok_or("Not a drive root")?;
    if drive.len() != 2 || !drive.as_bytes()[0].is_ascii_alphabetic() || !drive.ends_with(':') {
        return Err("Expected a local drive letter".into());
    }
    let handle = OpenOptions::new()
        .access_mode(0)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(format!(r"\\.\{drive}"))
        .map_err(error)?;
    // DWORD alignment alone is insufficient for the 64-bit offsets in DISK_EXTENT.
    let mut buffer = vec![0u64; 2048];
    let mut used = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            handle.as_raw_handle(),
            IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS,
            std::ptr::null(),
            0,
            buffer.as_mut_ptr().cast(),
            (buffer.len() * 8) as u32,
            &mut used,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(error(std::io::Error::last_os_error()));
    }
    if used as usize > buffer.len() * 8 {
        return Err("Invalid disk extent buffer size".into());
    }
    let bytes = unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), used as usize) };
    parse_extents(bytes)
}

fn parse_extents(bytes: &[u8]) -> Result<BTreeSet<u32>, String> {
    let field = |at: usize| -> Result<u32, String> {
        Ok(u32::from_ne_bytes(
            bytes
                .get(at..at + 4)
                .and_then(|v| v.try_into().ok())
                .ok_or("Incomplete disk extent")?,
        ))
    };
    let count = field(0)? as usize;
    let start = std::mem::offset_of!(VOLUME_DISK_EXTENTS, Extents);
    let stride = std::mem::size_of::<DISK_EXTENT>();
    if count == 0 || count > bytes.len().saturating_sub(start) / stride {
        return Err("Invalid disk extent count".into());
    }
    (0..count)
        .map(|n| field(start + n * stride + std::mem::offset_of!(DISK_EXTENT, DiskNumber)))
        .collect()
}

pub(super) fn separate(s: &AppState, dest: &Volume) -> Result<(), String> {
    copy_queue::validate_destination(dest, &s.volumes, s.fixture)?;
    if s.fixture {
        return Ok(());
    }
    let target = disks(&dest.root).map_err(|e| {
        format!(
            "Could not determine the physical disk for {}. {e}",
            dest.root
        )
    })?;
    for source in &s.volumes {
        let source_disks = disks(&source.root).map_err(|e| {
            format!(
                "Could not determine the physical disk for {}. {e}",
                source.root
            )
        })?;
        if !target.is_disjoint(&source_disks) {
            return Err(format!("{} shares a physical disk with {}. Erasing that disk would also erase this backup.",dest.root,source.root));
        }
    }
    Ok(())
}

pub(super) fn journal_export(s: &AppState, dest: &Volume, journal_hash: &str) -> Value {
    let probe = || -> Result<Value, String> {
        copy_queue::validate_destination(dest, &s.volumes, s.fixture)?;
        let parent = Path::new(&dest.root).join("PC Migration Helper journal export");
        let _root = copy_queue::guard_copy_state_directory(&parent)?;
        let mut dirs = Vec::new();
        for entry in fs::read_dir(&parent).map_err(error)? {
            let entry = entry.map_err(error)?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some((stamp, serial)) = export_order(&name) {
                dirs.push((stamp, serial, entry.path()));
            }
        }
        let (_, _, dir) = dirs
            .into_iter()
            .max()
            .ok_or("No dated journal export was found.")?;
        let _guards = copy_queue::guard_copy_state_directory(&dir)?;
        let path = dir.join(
            s.data_path
                .file_name()
                .ok_or("Journal filename unavailable")?,
        );
        let file = File::options()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&path)
            .map_err(error)?;
        let meta = file.metadata().map_err(error)?;
        if !meta.is_file() || filesystem::reparse(&meta) {
            return Err("Export is not an ordinary file.".into());
        }
        let mut digest = Sha256::new();
        let current_size = fs::metadata(&s.data_path).map_err(error)?.len();
        if meta.len() != current_size {
            return Err("The latest export differs from the saved journal. Use Export journal for a current copy.".into());
        }
        let read = std::io::copy(&mut file.take(current_size.saturating_add(1)), &mut digest)
            .map_err(error)?;
        if read != current_size || format!("{:x}", digest.finalize()) != journal_hash {
            return Err("The latest export differs from the saved journal. Use Export journal for a current copy.".into());
        }
        Ok(
            json!({"state":"matched","path":path,"detail":"Latest exported journal matched the saved journal byte for byte at the time of this check."}),
        )
    };
    probe().unwrap_or_else(|e|json!({"state":"unverified","detail":format!("Current external journal export could not be verified. {e}")}))
}

fn export_order(name: &str) -> Option<(String, u32)> {
    let bytes = name.as_bytes();
    if bytes.len() < 15
        || bytes[8] != b'-'
        || !bytes[..8]
            .iter()
            .chain(&bytes[9..15])
            .all(u8::is_ascii_digit)
    {
        return None;
    }
    let suffix = name.get(15..)?;
    let serial = if suffix.is_empty() {
        1
    } else {
        suffix.strip_prefix('-')?.parse().ok()?
    };
    Some((name[..15].into(), serial))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validates_all_physical_extents_and_rejects_unknown_topology() {
        let start = std::mem::offset_of!(VOLUME_DISK_EXTENTS, Extents);
        let stride = std::mem::size_of::<DISK_EXTENT>();
        let mut buf = vec![0; start + 2 * stride];
        buf[..4].copy_from_slice(&2u32.to_ne_bytes());
        buf[start..start + 4].copy_from_slice(&1u32.to_ne_bytes());
        buf[start + stride..start + stride + 4].copy_from_slice(&3u32.to_ne_bytes());
        assert_eq!(parse_extents(&buf).unwrap(), BTreeSet::from([1, 3]));
        assert!(parse_extents(&buf[..start + stride]).is_err());
        assert!(parse_extents(&[0; 4]).is_err());
        assert!(export_order("20261120-113500-10") > export_order("20261120-113500-2"));
    }
}
