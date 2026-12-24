//! Metadata identity checks for explicitly immutable source snapshots.
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::{
    fs::{File, Metadata},
    path::{Path, PathBuf},
    time::SystemTime,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Stamp {
    bytes: u64,
    modified: SystemTime,
    created: Option<SystemTime>,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
    #[cfg(windows)]
    identity: WindowsFileId,
}

#[cfg(windows)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WindowsFileId {
    Id128(u64, [u8; 16]),
    Id64(u32, u64),
    Unavailable,
}

#[cfg(any(windows, test))]
pub(crate) fn is_unsupported_query_error(err: &std::io::Error) -> bool {
    matches!(err.raw_os_error(), Some(1 | 50 | 58 | 87 | 124))
}

#[cfg(any(windows, test))]
pub(crate) fn is_unsupported_canonicalize_error(err: &std::io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(1 | 50 | 58 | 87 | 120 | 124 | 1005)
    )
}

#[cfg(any(windows, test))]
fn normalize_lexical(path: &Path) -> std::io::Result<PathBuf> {
    use std::path::Component;
    let abs = std::path::absolute(path)?;
    let mut normalized = PathBuf::new();
    for component in abs.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(
                    normalized.components().next_back(),
                    Some(Component::Normal(_))
                ) {
                    normalized.pop();
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    Ok(normalized)
}

#[cfg(any(windows, test))]
fn canonicalize_with_fallback(
    path: &Path,
    canonicalize: impl FnOnce(&Path) -> std::io::Result<PathBuf>,
    metadata: impl FnOnce(&Path) -> std::io::Result<()>,
) -> std::io::Result<PathBuf> {
    match canonicalize(path) {
        Ok(resolved) => Ok(resolved),
        Err(err) if is_unsupported_canonicalize_error(&err) => {
            metadata(path)?;
            normalize_lexical(path)
        }
        Err(err) => Err(err),
    }
}

pub(crate) fn canonicalize_existing(path: impl AsRef<Path>) -> std::io::Result<PathBuf> {
    let path = path.as_ref();
    #[cfg(windows)]
    {
        canonicalize_with_fallback(
            path,
            |p| std::fs::canonicalize(p),
            |p| std::fs::metadata(p).map(|_| ()),
        )
    }
    #[cfg(not(windows))]
    {
        std::fs::canonicalize(path)
    }
}
impl Stamp {
    fn new(meta: Metadata, #[cfg(windows)] file: &File) -> Result<Self, String> {
        Ok(Self {
            bytes: meta.len(),
            modified: meta.modified().map_err(|e| e.to_string())?,
            created: meta.created().ok(),
            #[cfg(unix)]
            identity: (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec()),
            #[cfg(windows)]
            identity: windows_identity(file)?,
        })
    }
    pub(crate) fn from_path(path: &Path) -> Result<Self, String> {
        #[cfg(windows)]
        {
            if !std::fs::metadata(path)
                .map_err(|e| e.to_string())?
                .is_file()
            {
                return Err("source snapshots require regular files".into());
            }
            let file = File::open(path).map_err(|e| e.to_string())?;
            Self::from_file(&file)
        }
        #[cfg(not(windows))]
        {
            Self::new(std::fs::metadata(path).map_err(|e| e.to_string())?)
        }
    }
    fn from_file(file: &File) -> Result<Self, String> {
        Self::new(
            file.metadata().map_err(|e| e.to_string())?,
            #[cfg(windows)]
            file,
        )
    }
}
#[cfg(windows)]
fn windows_identity(file: &File) -> Result<WindowsFileId, String> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ID_INFO, FileIdInfo, GetFileInformationByHandle,
        GetFileInformationByHandleEx,
    };
    let mut info = FILE_ID_INFO::default();
    // SAFETY: the live File owns this handle; the exact writable FILE_ID_INFO
    // buffer and size match FileIdInfo. Volume +128-bit ID distinguish replaced
    // files even when timestamps/length collide, including on ReFS.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&mut info as *mut FILE_ID_INFO).cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    } != 0
    {
        return Ok(WindowsFileId::Id128(
            info.VolumeSerialNumber,
            info.FileId.Identifier,
        ));
    }
    let err = std::io::Error::last_os_error();
    if !is_unsupported_query_error(&err) {
        return Err(err.to_string());
    }
    let mut legacy = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // SAFETY: the live File owns this handle, and the output pointer provides
    // properly aligned storage for BY_HANDLE_FILE_INFORMATION.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), legacy.as_mut_ptr()) } != 0 {
        // SAFETY: the successful call initialized the complete struct.
        let legacy = unsafe { legacy.assume_init() };
        let file_index = (u64::from(legacy.nFileIndexHigh) << 32) | u64::from(legacy.nFileIndexLow);
        return Ok(WindowsFileId::Id64(legacy.dwVolumeSerialNumber, file_index));
    }
    let err = std::io::Error::last_os_error();
    if is_unsupported_query_error(&err) {
        Ok(WindowsFileId::Unavailable)
    } else {
        Err(err.to_string())
    }
}
/// An explicitly selected path and its resolved target at indexing time.
/// Checking both sides detects symlink retargeting even if the old target survives.
/// On Windows network/virtual drives that reject canonicalization, this falls back
/// to lexical absolute normalization (relying on the file stamp check for mutation).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceBinding {
    pub requested: PathBuf,
    pub resolved: PathBuf,
}
impl SourceBinding {
    /// # Errors
    /// Missing target, invalid current directory or filesystem error.
    pub fn capture(path: impl AsRef<Path>) -> Result<Self, String> {
        let path = path.as_ref();
        let requested = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .map_err(|e| e.to_string())?
                .join(path)
        };
        let resolved = canonicalize_existing(&requested).map_err(|e| e.to_string())?;
        Ok(Self {
            requested,
            resolved,
        })
    }
    /// # Errors
    /// The supplied path disappeared or now resolves to another source.
    pub fn check(&self) -> Result<(), String> {
        let resolved = canonicalize_existing(&self.requested).map_err(|e| e.to_string())?;
        if resolved != self.resolved {
            return Err("source path binding changed; reopen the immutable snapshot".into());
        }
        Ok(())
    }
}
#[derive(Debug)]
pub(crate) struct Snapshot {
    pub path: PathBuf,
    stamp: Stamp,
    pub binding: SourceBinding,
}
impl Snapshot {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, String> {
        let binding = SourceBinding::capture(path)?;
        let path = binding.resolved.clone();
        let stamp = Stamp::from_path(&path)?;
        Ok(Self {
            path,
            stamp,
            binding,
        })
    }
    #[cfg(any(
        feature = "hdf5",
        feature = "cbf",
        feature = "edf",
        feature = "native",
        feature = "tiff"
    ))]
    pub fn bytes(&self) -> u64 {
        self.stamp.bytes
    }
    pub fn check(&self) -> Result<(), String> {
        self.binding.check()?;
        let now = Stamp::from_path(&self.path)?;
        if now != self.stamp {
            return Err("source changed; reopen the immutable snapshot".into());
        }
        Ok(())
    }
    pub fn check_handle(&self, file: &std::fs::File) -> Result<(), String> {
        if Stamp::from_file(file)? != self.stamp {
            return Err("source handle changed while opening snapshot".into());
        }
        self.check()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_windows_unsupported_query_error_codes() {
        for code in [1, 50, 58, 87, 124] {
            let err = std::io::Error::from_raw_os_error(code);
            assert!(is_unsupported_query_error(&err), "expected code {code}");
            assert!(
                is_unsupported_canonicalize_error(&err),
                "expected canonicalize code {code}"
            );
        }
        for code in [120, 1005] {
            let err = std::io::Error::from_raw_os_error(code);
            assert!(
                !is_unsupported_query_error(&err),
                "unexpected identity code {code}"
            );
            assert!(
                is_unsupported_canonicalize_error(&err),
                "expected canonicalize code {code}"
            );
        }
        for code in [2, 5, 32] {
            let err = std::io::Error::from_raw_os_error(code);
            assert!(!is_unsupported_query_error(&err), "unexpected code {code}");
            assert!(
                !is_unsupported_canonicalize_error(&err),
                "unexpected canonicalize code {code}"
            );
        }
    }

    #[test]
    fn normalize_lexical_collapses_dot_and_parent_segments() {
        #[cfg(unix)]
        {
            assert_eq!(
                normalize_lexical(Path::new("/a/b/./c/../d/file.tif")).unwrap(),
                PathBuf::from("/a/b/d/file.tif")
            );
            assert_eq!(
                normalize_lexical(Path::new("/../a/file.tif")).unwrap(),
                PathBuf::from("/a/file.tif")
            );
            let rel = normalize_lexical(Path::new("dir/./sub/../file.tif")).unwrap();
            assert!(rel.is_absolute());
            assert!(rel.ends_with("dir/file.tif"));
        }
        #[cfg(windows)]
        {
            assert_eq!(
                normalize_lexical(Path::new(r"Q:\a\.\b\..\c\file.tif")).unwrap(),
                PathBuf::from(r"Q:\a\c\file.tif")
            );
            assert_eq!(
                normalize_lexical(Path::new(r"Q:\..\x.tif")).unwrap(),
                PathBuf::from(r"Q:\x.tif")
            );
            assert_eq!(
                normalize_lexical(Path::new(r"\\?\Q:\a\.\b\..\x.tif")).unwrap(),
                PathBuf::from(r"\\?\Q:\a\x.tif")
            );
            let rel = normalize_lexical(Path::new(r"dir\.\sub\..\file.tif")).unwrap();
            assert!(rel.is_absolute());
            assert!(rel.ends_with(r"dir\file.tif"));
        }
    }

    #[test]
    fn canonicalize_with_fallback_handles_unsupported_query_and_preserves_real_errors() {
        #[cfg(unix)]
        let (existing, expected) = (Path::new("/a/./b/../c.tif"), PathBuf::from("/a/c.tif"));
        #[cfg(windows)]
        let (existing, expected) = (
            Path::new(r"Q:\a\.\b\..\c.tif"),
            PathBuf::from(r"Q:\a\c.tif"),
        );
        let resolved = canonicalize_with_fallback(
            existing,
            |_| Err(std::io::Error::from_raw_os_error(87)),
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(resolved, expected);

        let call_not_impl = canonicalize_with_fallback(
            existing,
            |_| Err(std::io::Error::from_raw_os_error(120)),
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(call_not_impl, expected);

        let missing_meta = canonicalize_with_fallback(
            existing,
            |_| Err(std::io::Error::from_raw_os_error(87)),
            |_| Err(std::io::Error::from(std::io::ErrorKind::NotFound)),
        );
        assert_eq!(
            missing_meta.unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );

        let not_found = canonicalize_with_fallback(
            existing,
            |_| Err(std::io::Error::from_raw_os_error(2)),
            |_| panic!("metadata must not run for unrelated errors"),
        );
        assert_eq!(not_found.unwrap_err().raw_os_error(), Some(2));

        let denied = canonicalize_with_fallback(
            existing,
            |_| Err(std::io::Error::from_raw_os_error(5)),
            |_| panic!("metadata must not run for unrelated errors"),
        );
        assert_eq!(denied.unwrap_err().raw_os_error(), Some(5));
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use std::os::windows::{fs::MetadataExt, io::AsRawHandle};
    use windows_sys::Win32::{Foundation::FILETIME, Storage::FileSystem::SetFileTime};

    #[test]
    fn replacement_with_identical_size_and_timestamps_invalidates_snapshot_and_cache_stamp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source");
        let other = dir.path().join("replacement");
        std::fs::write(&path, b"original").unwrap();
        let snapshot = Snapshot::open(&path).unwrap();
        let original_handle = File::open(&path).unwrap();
        let original = original_handle.metadata().unwrap();
        let time = |v: u64| FILETIME {
            dwLowDateTime: v as u32,
            dwHighDateTime: (v >> 32) as u32,
        };
        std::fs::write(&other, b"replaced").unwrap();
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&other)
            .unwrap();
        let created = time(original.creation_time());
        let modified = time(original.last_write_time());
        // SAFETY: writable live handle; both input FILETIMEs remain valid for
        // the call. A null access-time pointer intentionally leaves it alone.
        assert_ne!(
            unsafe { SetFileTime(file.as_raw_handle(), &created, std::ptr::null(), &modified) },
            0
        );
        drop(file);
        let replacement = Stamp::from_path(&other).unwrap();
        assert_eq!(replacement.bytes, snapshot.stamp.bytes);
        assert_eq!(replacement.modified, snapshot.stamp.modified);
        assert_eq!(replacement.created, snapshot.stamp.created);
        assert_ne!(replacement.identity, snapshot.stamp.identity);
        std::fs::rename(&other, &path).unwrap();
        assert!(snapshot.check().is_err());
        assert!(snapshot.check_handle(&original_handle).is_err());
        // The decoded-count cache uses this same stamp, so it must invalidate
        // rather than serve a cached frame from the replaced file.
        assert_ne!(Stamp::from_path(&path).unwrap(), snapshot.stamp);
    }
}
