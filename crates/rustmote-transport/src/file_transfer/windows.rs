//! Keep an exclusive file handle from validation through publication. No
//! path-based replacement or deletion after closing a verified partial file.
use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::mem::{offset_of, size_of};
use std::os::windows::{
    ffi::{OsStrExt, OsStringExt},
    fs::{MetadataExt, OpenOptionsExt},
    io::AsRawHandle,
};
use std::path::{Path, PathBuf};
use std::ptr;

use super::invalid;
use windows_sys::Win32::Storage::FileSystem::*;

fn final_path(file: &File) -> io::Result<PathBuf> {
    let mut buf = vec![0u16; 32768];
    // SAFETY: handle is borrowed and the supplied capacity counts UTF-16 units.
    let len = unsafe {
        GetFinalPathNameByHandleW(
            file.as_raw_handle(),
            buf.as_mut_ptr(),
            buf.len() as u32,
            FILE_NAME_NORMALIZED,
        )
    } as usize;
    if len == 0 {
        return Err(io::Error::last_os_error());
    }
    if len >= buf.len() {
        return Err(invalid("download path too long"));
    }
    Ok(PathBuf::from(OsString::from_wide(&buf[..len])))
}

pub(super) fn open_dir(path: &Path) -> io::Result<(File, PathBuf)> {
    let dir = File::options()
        .read(true)
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let meta = dir.metadata()?;
    if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(invalid("unsafe download directory"));
    }
    let root = final_path(&dir)?;
    // Reject redirection through an ancestor junction, including Downloads.
    let requested = std::path::absolute(path)?;
    let plain = root.to_string_lossy();
    let plain = plain.strip_prefix(r"\\?\").unwrap_or(&plain);
    if !plain.eq_ignore_ascii_case(&requested.to_string_lossy()) && requested != root {
        return Err(invalid("redirected download directory"));
    }
    Ok((dir, root))
}

pub(super) fn available(dir: &Path) -> io::Result<u64> {
    let path: Vec<_> = dir.as_os_str().encode_wide().chain([0]).collect();
    let mut bytes = 0;
    // SAFETY: path is NUL-terminated, and remaining outputs are optional.
    if unsafe { GetDiskFreeSpaceExW(path.as_ptr(), &mut bytes, ptr::null_mut(), ptr::null_mut()) }
        == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(bytes)
}

pub(super) fn open_part(path: &Path) -> io::Result<File> {
    let mut options = File::options();
    options
        .read(true)
        .write(true)
        .access_mode(FILE_GENERIC_READ | FILE_GENERIC_WRITE | DELETE)
        .share_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    let file = match options.create_new(true).open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            options.create_new(false).open(path)?
        }
        Err(e) => return Err(e),
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: file remains live through the query and info is writable.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if info.dwFileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY) != 0
        || info.nNumberOfLinks != 1
        || final_path(&file)? != path
    {
        return Err(invalid("unsafe partial file"));
    }
    Ok(file)
}

pub(super) fn publish(file: &File, partial: &Path, target: &Path) -> io::Result<()> {
    if final_path(file)? != partial || partial.parent() != target.parent() {
        return Err(invalid("download directory changed"));
    }
    let name: Vec<u16> = target.as_os_str().encode_wide().collect();
    let bytes = name.len() * size_of::<u16>();
    let length = size_of::<FILE_RENAME_INFO>() + bytes;
    // usize alignment is sufficient for HANDLE. Zero initializes RootDirectory,
    // ReplaceIfExists=false, padding and the trailing NUL.
    let mut data = vec![0usize; length.div_ceil(size_of::<usize>())];
    let info = data.as_mut_ptr().cast::<FILE_RENAME_INFO>();
    // SAFETY: the flexible filename field is backed by the full allocation.
    // FileNameLength excludes the trailing NUL, as required by Win32.
    let ok = unsafe {
        (*info).FileNameLength = bytes as u32;
        let dst = info
            .cast::<u8>()
            .add(offset_of!(FILE_RENAME_INFO, FileName))
            .cast::<u16>();
        ptr::copy_nonoverlapping(name.as_ptr(), dst, name.len());
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileRenameInfo,
            info.cast(),
            length as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(super) fn discard(file: &File, _path: &Path) -> io::Result<()> {
    let info = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: this handle was opened with DELETE access, info lives for the call.
    let ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfo,
            ptr::from_ref(&info).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
