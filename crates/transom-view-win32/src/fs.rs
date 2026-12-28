// SPDX-License-Identifier: Apache-2.0
//! Files by handle, for the files a copy offers to the remote computer: what a path or a
//! folder's entry is, without following a link to get there; which file it is; and a
//! folder's names and entries, read through the folder's own handle.
//!
//! Win32 has no `openat`: `CreateFileW` resolves the whole path each time, every folder
//! on the way included. So a folder's entries are opened with `NtCreateFile` relative
//! to the folder's handle (as std's `remove_dir_all` does): only the entry's own name is
//! looked up, in the folder that was opened, whatever has happened to the folder's path
//! since. A folder is held without `FILE_SHARE_DELETE` while it's walked, so it can't
//! be renamed, moved or deleted meanwhile either (nor replaced by a link at its path).
//!
//! Nothing is opened through a link: an open never follows a symbolic link, junction or
//! mount point at the end of the name (any reparse point whose tag is a name surrogate),
//! and such an entry is reported as [`Entry::Link`]. Other reparse points are files and
//! folders that a filter keeps elsewhere (OneDrive placeholders, compressed or
//! deduplicated files): they're opened again the usual way, so that the filter supplies
//! their content, and that second open must reach the same file (by [`FileId`]).
//!
//! Every open asks for identification-level impersonation only, so that a named pipe
//! put in a file's place can't act as this user.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr;

use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{
    FILE_OPEN, FILE_OPEN_REPARSE_POINT, FILE_SYNCHRONOUS_IO_NONALERT, NtCreateFile,
};
use windows_sys::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES, HANDLE, RtlNtStatusToDosError, UNICODE_STRING,
};
use windows_sys::Win32::Security::{
    SECURITY_QUALITY_OF_SERVICE, SECURITY_STATIC_TRACKING, SecurityIdentification,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_ATTRIBUTE_TAG_INFO, FILE_BASIC_INFO, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_FULL_DIR_INFO, FILE_GENERIC_READ, FILE_ID_INFO,
    FILE_INFO_BY_HANDLE_CLASS, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_STANDARD_INFO, FILE_TYPE_DISK, FileAttributeTagInfo,
    FileBasicInfo, FileFullDirectoryInfo, FileFullDirectoryRestartInfo, FileIdInfo,
    FileStandardInfo, GetFileInformationByHandle, GetFileInformationByHandleEx, GetFileType,
    SECURITY_IDENTIFICATION, SYNCHRONIZE,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

use crate::dirinfo;

// The layout `dirinfo` reads.
const _: () = {
    assert!(std::mem::offset_of!(FILE_FULL_DIR_INFO, NextEntryOffset) == dirinfo::NEXT_OFFSET);
    assert!(
        std::mem::offset_of!(FILE_FULL_DIR_INFO, FileNameLength) == dirinfo::NAME_LENGTH_OFFSET
    );
    assert!(std::mem::offset_of!(FILE_FULL_DIR_INFO, FileName) == dirinfo::NAME_OFFSET);
};

/// `IsReparseTagNameSurrogate`: the reparse point stands for another name (a symbolic
/// link, a junction or mount point, a WSL symlink).
const NAME_SURROGATE: u32 = 0x2000_0000;
/// Opens for a walk: enough to list a folder and read what a file is. Without
/// `FILE_SHARE_DELETE`, so that a folder isn't renamed or deleted while it's held.
const WALK_ACCESS: u32 = FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | SYNCHRONIZE;
const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
const SHARE_HELD: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE;

/// Which file a handle is open on: its volume's serial number and its ID on that
/// volume. Two handles with the same `FileId` are open on the same file. A file system
/// that gives neither kind of ID has no `FileId`, and its files can't be opened through
/// this module.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileId {
    /// The 128-bit ID (`FILE_ID_INFO`), where the file system has one (NTFS, ReFS).
    Full { volume: u64, file: [u8; 16] },
    /// The 64-bit file index (FAT, exFAT, some network file systems), which a new file
    /// can reuse once the old one is gone.
    Index { volume: u32, index: u64 },
}

/// A path or folder entry, as opened without following a link to it.
#[derive(Debug)]
pub enum Entry {
    /// A regular file: which one, and its size then.
    File { id: FileId, size: u64 },
    /// A folder, held open.
    Dir(Dir),
    /// A symbolic link, junction or mount point: not followed.
    Link,
    /// Something that is neither a file nor a folder (a device, a pipe).
    Other,
}

/// A folder, held open without `FILE_SHARE_DELETE`: it can't be renamed, moved or
/// deleted while this lives. Its names are listed and its entries opened through this
/// handle, not by path.
#[derive(Debug)]
pub struct Dir {
    handle: File,
    id: FileId,
}

/// Open what is at `path` without following a link at its end (folders on the way to
/// it are followed). A folder is held open: see [`Dir`].
pub fn open(path: &Path) -> io::Result<Entry> {
    entry(&Name::Path(path))
}

/// Open the regular file at `path` for reading, if it is still the file `id` (and not
/// a link to it, which isn't followed).
pub fn open_file(path: &Path, id: FileId) -> io::Result<File> {
    let name = Name::Path(path);
    let file = name.open(FILE_GENERIC_READ, SHARE_ALL, false)?;
    let class = classify(&file)?;
    if class.kind != Kind::File || file_id(&file)? != id {
        return Err(io::Error::other("not the file that was offered"));
    }
    if !class.filtered {
        return Ok(file);
    }
    // A filter supplies its content: open it the usual way, and make sure that reached
    // the same file (not a link put in its place since).
    let file = name.open(FILE_GENERIC_READ, SHARE_ALL, true)?;
    if classify(&file)?.kind != Kind::File || file_id(&file)? != id {
        return Err(io::Error::other("not the file that was offered"));
    }
    Ok(file)
}

impl Dir {
    /// Which folder this is.
    pub fn id(&self) -> FileId {
        self.id
    }

    /// The names in the folder (without `.` and `..`), in the order the file system
    /// lists them.
    pub fn names(&self) -> io::Result<Vec<OsString>> {
        // 64 KiB, the most some network file systems return at once; 8-byte aligned, as
        // the entries are.
        let mut buf = vec![0u64; 8 * 1024];
        let bytes = u32::try_from(size_of_val(buf.as_slice())).map_err(io::Error::other)?;
        let mut class = FileFullDirectoryRestartInfo;
        let mut names = Vec::new();
        loop {
            // A call that returned nothing (it can't, but) then reads as a malformed
            // entry, not as the previous batch again.
            buf.fill(0);
            // SAFETY: `buf` is writable for `bytes` bytes and 8-byte aligned, as the
            // FILE_FULL_DIR_INFO entries that these classes write need; the handle is an
            // open folder, borrowed for the call.
            let ok = unsafe {
                GetFileInformationByHandleEx(
                    self.handle.as_raw_handle(),
                    class,
                    buf.as_mut_ptr().cast(),
                    bytes,
                )
            };
            if ok == 0 {
                let e = io::Error::last_os_error();
                let empty = class == FileFullDirectoryRestartInfo
                    && e.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32);
                if empty || e.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                    break;
                }
                return Err(e);
            }
            class = FileFullDirectoryInfo;
            let raw: Vec<u8> = buf.iter().flat_map(|w| w.to_ne_bytes()).collect();
            let before = names.len();
            dirinfo::names(&raw, &mut names)
                .filter(|_| names[before..].iter().all(|n| !n.is_empty()))
                .ok_or_else(|| io::Error::other("a malformed folder listing"))?;
        }
        Ok(names.iter().map(|n| OsString::from_wide(n)).collect())
    }

    /// The entry `name` (one name, as [`names`](Self::names) gives it) in this folder,
    /// opened through the folder's handle without following a link to it.
    pub fn open(&self, name: &OsStr) -> io::Result<Entry> {
        let wide: Vec<u16> = name.encode_wide().collect();
        // NUL, `/`, `\` and `:` (which would name a stream), or `.` and `..`: not a name
        // in this folder.
        let plain = !wide.is_empty()
            && wide != [u16::from(b'.')]
            && wide != [u16::from(b'.'); 2]
            && !wide.iter().any(|&c| matches!(c, 0 | 0x2F | 0x3A | 0x5C));
        if !plain {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        entry(&Name::In(&self.handle, &wide))
    }
}

/// Where an entry is: a path, or one name in an open folder.
enum Name<'a> {
    Path(&'a Path),
    In(&'a File, &'a [u16]),
}

impl Name<'_> {
    /// Open it, synchronously, following a link at its end only if `follow`.
    fn open(&self, access: u32, share: u32, follow: bool) -> io::Result<File> {
        match *self {
            Name::Path(path) => std::fs::OpenOptions::new()
                .access_mode(access)
                .share_mode(share)
                .custom_flags(
                    FILE_FLAG_BACKUP_SEMANTICS
                        | if follow {
                            0
                        } else {
                            FILE_FLAG_OPEN_REPARSE_POINT
                        },
                )
                .security_qos_flags(SECURITY_IDENTIFICATION)
                .open(path),
            Name::In(dir, name) => open_in(dir, name, access, share, follow),
        }
    }
}

/// Open `name` in the folder open at `dir`, relative to that handle: only `name` is
/// looked up, in that folder.
fn open_in(dir: &File, name: &[u16], access: u32, share: u32, follow: bool) -> io::Result<File> {
    let bytes = u16::try_from(size_of_val(name))
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidFilename))?;
    let object = UNICODE_STRING {
        Length: bytes,
        MaximumLength: bytes,
        Buffer: name.as_ptr().cast_mut(),
    };
    let qos = SECURITY_QUALITY_OF_SERVICE {
        Length: size_of::<SECURITY_QUALITY_OF_SERVICE>() as u32,
        ImpersonationLevel: SecurityIdentification,
        ContextTrackingMode: SECURITY_STATIC_TRACKING,
        EffectiveOnly: 0,
    };
    let attributes = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: dir.as_raw_handle(),
        ObjectName: &object,
        Attributes: 0,
        SecurityDescriptor: ptr::null(),
        SecurityQualityOfService: &qos,
    };
    let mut handle: HANDLE = ptr::null_mut();
    let mut status_block = IO_STATUS_BLOCK::default();
    let options = FILE_SYNCHRONOUS_IO_NONALERT | if follow { 0 } else { FILE_OPEN_REPARSE_POINT };
    // SAFETY: every pointer is to a local that outlives the call: `object` (whose
    // buffer is `name`, borrowed for the call, `bytes` long, and only read), `qos` and
    // `attributes` for the inputs, `handle` and `status_block` for the outputs, which
    // are all NtCreateFile writes. `dir` is an open folder handle, borrowed for the
    // call. No allocation size or extended attributes (null, 0) for FILE_OPEN.
    let status = unsafe {
        NtCreateFile(
            &mut handle,
            access,
            &attributes,
            &mut status_block,
            ptr::null(),
            0,
            share,
            FILE_OPEN,
            options,
            ptr::null(),
            0,
        )
    };
    if status < 0 {
        // SAFETY: maps one error code to another; nothing else.
        let code = unsafe { RtlNtStatusToDosError(status) };
        return Err(io::Error::from_raw_os_error(code as i32));
    }
    // SAFETY: NtCreateFile succeeded, so `handle` is a new handle that nothing else owns.
    Ok(File::from(unsafe { OwnedHandle::from_raw_handle(handle) }))
}

/// Open `name` for a walk and say what it is. A folder is opened a second time, to
/// hold it without `FILE_SHARE_DELETE` (and, if a filter keeps it, the usual way), and
/// must be the same folder then.
fn entry(name: &Name) -> io::Result<Entry> {
    let file = name.open(WALK_ACCESS, SHARE_ALL, false)?;
    let class = classify(&file)?;
    match class.kind {
        Kind::Link => Ok(Entry::Link),
        Kind::Other => Ok(Entry::Other),
        Kind::File => Ok(Entry::File {
            id: file_id(&file)?,
            size: class.size,
        }),
        Kind::Dir => {
            let id = file_id(&file)?;
            // (`file` stays open meanwhile, so the folder can't go and another take its
            // ID.)
            let handle = name.open(WALK_ACCESS, SHARE_HELD, class.filtered)?;
            if classify(&handle)?.kind != Kind::Dir || file_id(&handle)? != id {
                return Err(io::Error::other("the folder was replaced"));
            }
            Ok(Entry::Dir(Dir { handle, id }))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    File,
    Dir,
    Link,
    Other,
}

/// What a handle is open on, from the handle.
struct Class {
    kind: Kind,
    /// A reparse point that isn't a link: a filter keeps its content.
    filtered: bool,
    /// A file's size (end of file).
    size: u64,
}

fn classify(file: &File) -> io::Result<Class> {
    let other = |kind| Class {
        kind,
        filtered: false,
        size: 0,
    };
    // SAFETY: takes an open handle, borrowed for the call, and only reads its type.
    if unsafe { GetFileType(file.as_raw_handle()) } != FILE_TYPE_DISK {
        return Ok(other(Kind::Other));
    }
    // The attributes first, and the reparse tag only for a reparse point: FAT and exFAT,
    // which have none, answer FileAttributeTagInfo with ERROR_INVALID_PARAMETER.
    // SAFETY: FileBasicInfo writes a FILE_BASIC_INFO.
    let basic: FILE_BASIC_INFO = unsafe { query(file, FileBasicInfo) }?;
    let reparse = basic.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0;
    if reparse {
        // SAFETY: FileAttributeTagInfo writes a FILE_ATTRIBUTE_TAG_INFO.
        let tag: FILE_ATTRIBUTE_TAG_INFO = unsafe { query(file, FileAttributeTagInfo) }?;
        if tag.ReparseTag & NAME_SURROGATE != 0 {
            return Ok(other(Kind::Link));
        }
    }
    if basic.FileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
        return Ok(Class {
            kind: Kind::Dir,
            filtered: reparse,
            size: 0,
        });
    }
    // SAFETY: FileStandardInfo writes a FILE_STANDARD_INFO.
    let standard: FILE_STANDARD_INFO = unsafe { query(file, FileStandardInfo) }?;
    Ok(Class {
        kind: Kind::File,
        filtered: reparse,
        size: u64::try_from(standard.EndOfFile).unwrap_or(0),
    })
}

/// The file `file` is open on.
fn file_id(file: &File) -> io::Result<FileId> {
    // SAFETY: FileIdInfo writes a FILE_ID_INFO.
    if let Ok(info) = unsafe { query::<FILE_ID_INFO>(file, FileIdInfo) }
        && info.FileId.Identifier != [0; 16]
    {
        return Ok(FileId::Full {
            volume: info.VolumeSerialNumber,
            file: info.FileId.Identifier,
        });
    }
    // File systems without 128-bit IDs (FAT, exFAT) answer FileIdInfo with an error.
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `info` is the structure GetFileInformationByHandle writes, and outlives
    // the call; the handle is open, borrowed for the call.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    if index == 0 {
        return Err(io::Error::other("the file system gives no file ID"));
    }
    Ok(FileId::Index {
        volume: info.dwVolumeSerialNumber,
        index,
    })
}

/// `GetFileInformationByHandleEx` for a class whose answer is one fixed-size structure.
///
/// # Safety
///
/// `T` must be the structure that `class` writes: a plain `#[repr(C)]` structure of
/// integers and arrays of them (any bytes are a valid `T`), with no trailing
/// variable-length part.
unsafe fn query<T: Default>(file: &File, class: FILE_INFO_BY_HANDLE_CLASS) -> io::Result<T> {
    let mut out = T::default();
    // SAFETY: `out` is a `T`, writable for `size_of::<T>()` bytes, which is what `class`
    // writes (the caller's promise) and any bytes of which are valid; the handle is
    // open, borrowed for the call.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            class,
            (&raw mut out).cast(),
            size_of::<T>() as u32,
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// A scratch folder under the system temp folder, removed on drop.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let p = std::env::temp_dir().join(format!(
                "transom-win32-test-{name}-{}-{nanos:x}",
                std::process::id()
            ));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A junction at `link` to the folder `target` (no privilege needed, unlike a
    /// symbolic link).
    fn junction(link: &Path, target: &Path) {
        let ok = std::process::Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(link)
            .arg(target)
            .output()
            .is_ok_and(|o| o.status.success());
        assert!(ok, "mklink /J {} {}", link.display(), target.display());
    }

    fn file_of(e: Entry) -> (FileId, u64) {
        match e {
            Entry::File { id, size } => (id, size),
            other => panic!("not a file: {other:?}"),
        }
    }

    fn dir_of(e: Entry) -> Dir {
        match e {
            Entry::Dir(d) => d,
            other => panic!("not a folder: {other:?}"),
        }
    }

    #[test]
    fn files_folders_and_junctions_are_told_apart() {
        let t = Scratch::new("kinds");
        let outside = t.0.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let copied = t.0.join("copied");
        std::fs::create_dir_all(copied.join("sub")).unwrap();
        std::fs::write(copied.join("a.txt"), "hello").unwrap();
        junction(&copied.join("j"), &outside);

        let dir = dir_of(open(&copied).unwrap());
        let mut names = dir.names().unwrap();
        names.sort();
        assert_eq!(names, ["a.txt", "j", "sub"]);
        assert_eq!(file_of(dir.open("a.txt".as_ref()).unwrap()).1, 5);
        let sub = dir_of(dir.open("sub".as_ref()).unwrap());
        assert!(sub.names().unwrap().is_empty());
        assert!(matches!(dir.open("j".as_ref()).unwrap(), Entry::Link));
        assert!(matches!(open(&copied.join("j")).unwrap(), Entry::Link));
        for bad in ["", ".", "..", "sub\\..", "a/b", "a.txt:stream", "a\0b"] {
            assert!(dir.open(bad.as_ref()).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn file_ids_tell_files_apart() {
        let t = Scratch::new("ids");
        let a = t.0.join("a.txt");
        std::fs::write(&a, "one").unwrap();
        std::fs::write(t.0.join("b.txt"), "two").unwrap();
        let (id, _) = file_of(open(&a).unwrap());
        assert_eq!(file_of(open(&a).unwrap()).0, id, "the same file twice");
        assert_ne!(file_of(open(&t.0.join("b.txt")).unwrap()).0, id);
        assert!(open_file(&a, id).is_ok());

        // Moved aside and replaced: the new file at the path isn't the one.
        std::fs::rename(&a, t.0.join("moved.txt")).unwrap();
        std::fs::write(&a, "SECRET").unwrap();
        assert!(open_file(&a, id).is_err());
        assert!(open_file(&t.0.join("moved.txt"), id).is_ok());
        // Nor is a junction (or anything) in its place.
        std::fs::remove_file(&a).unwrap();
        junction(&a, &t.0);
        assert!(open_file(&a, id).is_err());
    }

    #[test]
    fn a_folder_held_for_a_walk_cant_be_renamed() {
        let t = Scratch::new("held");
        let sub = t.0.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let held = dir_of(open(&sub).unwrap());
        assert!(std::fs::rename(&sub, t.0.join("moved")).is_err());
        drop(held);
        std::fs::rename(&sub, t.0.join("moved")).unwrap();
    }

    #[test]
    fn an_entry_swapped_for_a_junction_after_the_listing_isnt_followed() {
        let t = Scratch::new("swap");
        let outside = t.0.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "not offered").unwrap();
        let copied = t.0.join("copied");
        std::fs::create_dir_all(copied.join("sub")).unwrap();
        let dir = dir_of(open(&copied).unwrap());
        assert_eq!(dir.names().unwrap(), ["sub"]);
        std::fs::rename(copied.join("sub"), copied.join("sub-moved")).unwrap();
        junction(&copied.join("sub"), &outside);
        assert!(matches!(dir.open("sub".as_ref()).unwrap(), Entry::Link));
    }
}
