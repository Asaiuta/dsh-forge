//! User-visible attributes preserved across a staged file replacement.
//! A byte replacement keeps the new mtime and the destination's own owner,
//! group and DACL — a staged sibling inherits them from where it is created,
//! and rewriting them would need privileges a normal caller does not hold.
//! Storage semantics a byte copy cannot reproduce are refused before anything
//! is staged; alternate streams and audit labels stay outside this contract.
use crate::budget::V2Error;
use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileIdentity {
    pub volume: u64,
    pub index: u64,
}

/// Stable object identity used when rolling back a file created by this
/// process. Hash equality alone cannot distinguish an identical competing file.
pub fn file_identity(path: &Path) -> Result<FileIdentity, V2Error> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata =
            std::fs::metadata(path).map_err(|error| failure("read file identity", path, error))?;
        Ok(FileIdentity {
            volume: metadata.dev(),
            index: metadata.ino(),
        })
    }
    #[cfg(windows)]
    {
        let file = std::fs::File::open(path)
            .map_err(|error| failure("open file identity", path, error))?;
        let (volume, index) = crate::read_v2::opened_identity(&file)?;
        Ok(FileIdentity { volume, index })
    }
    #[cfg(not(any(unix, windows)))]
    {
        let metadata =
            std::fs::metadata(path).map_err(|error| failure("read file identity", path, error))?;
        let modified = metadata
            .modified()
            .ok()
            .and_then(|value| value.duration_since(std::time::UNIX_EPOCH).ok())
            .unwrap_or_default();
        Ok(FileIdentity {
            volume: metadata.len(),
            index: modified.as_nanos() as u64,
        })
    }
}

pub struct PreservedAttributes {
    #[cfg(windows)]
    visible: u32,
    #[cfg(unix)]
    mode: u32,
}

fn failure(operation: &str, path: &Path, error: impl std::fmt::Display) -> V2Error {
    V2Error::eio(
        format!("{operation} {}: {error}", path.display()),
        "check file permissions; nothing is published until its attributes are restored",
    )
}

pub fn ensure_writable(path: &Path) -> Result<(), V2Error> {
    match std::fs::metadata(path) {
        Ok(meta) if meta.permissions().readonly() => Err(V2Error::eio(
            format!("readonly file: {}", path.display()),
            "clear readonly explicitly before changing this file",
        )),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(failure("inspect permissions", path, error)),
    }
}

impl PreservedAttributes {
    /// Capturing also refuses targets whose storage semantics a byte copy
    /// cannot reproduce, so the refusal happens before anything is staged.
    pub fn capture(path: &Path) -> Result<Self, V2Error> {
        #[cfg(windows)]
        {
            Ok(Self {
                visible: windows::attributes(path)?,
            })
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta =
                std::fs::metadata(path).map_err(|e| failure("capture attributes", path, e))?;
            Ok(Self {
                mode: meta.permissions().mode() & 0o7777,
            })
        }
    }

    /// Only bits this process already owns: the staged file is its own, so
    /// replaying attributes never asks for a privilege it lacks.
    pub fn apply_to(&self, path: &Path) -> Result<(), V2Error> {
        #[cfg(windows)]
        {
            windows::restore_attributes(path, self.visible)
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(self.mode))
                .map_err(|e| failure("restore permissions", path, e))
        }
    }
}

/// Used only for private staged files or a newly published copy during rollback.
/// Existing user targets must go through ensure_writable instead.
pub fn remove_owned(path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    if let Ok(meta) = std::fs::metadata(path) {
        if meta.permissions().readonly() {
            let mut permissions = meta.permissions();
            permissions.set_readonly(false);
            std::fs::set_permissions(path, permissions)?;
        }
    }
    std::fs::remove_file(path)
}

/// Publish a sibling stage without replacing a target created by another writer.
pub fn publish_no_replace(stage: &Path, target: &Path) -> Result<(), V2Error> {
    #[cfg(windows)]
    {
        windows::publish_no_replace(stage, target)
    }
    #[cfg(not(windows))]
    {
        std::fs::hard_link(stage, target)
            .map_err(|e| failure("publish without overwrite", target, e))?;
        // The target is already a complete inode. An orphan staging link is safe
        // and its owner retries cleanup when dropping the staging guard.
        let _ = std::fs::remove_file(stage);
        Ok(())
    }
}

#[cfg(windows)]
mod windows {
    use super::*;
    #[cfg(test)]
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileAttributesW(path: *const u16) -> u32;
        fn SetFileAttributesW(path: *const u16, attributes: u32) -> i32;
        fn MoveFileExW(source: *const u16, destination: *const u16, flags: u32) -> i32;
    }
    /// Win32 APIs do not inherit std::fs's long-path conversion. Keep UTF-16
    /// intact, normalize relative/drive-relative input, then add a verbatim prefix.
    pub(super) fn wide(path: &Path) -> Result<Vec<u16>, V2Error> {
        let absolute =
            std::path::absolute(path).map_err(|e| failure("resolve Windows path", path, e))?;
        let raw: Vec<u16> = absolute
            .as_os_str()
            .encode_wide()
            .map(|ch| if ch == b'/' as u16 { b'\\' as u16 } else { ch })
            .collect();
        if raw.contains(&0) {
            return Err(V2Error::eparam(
                "file path contains NUL",
                "pass a valid file path",
            ));
        }
        let slash = b'\\' as u16;
        let mut result = if raw.starts_with(&[slash, slash, b'?' as u16, slash])
            || raw.starts_with(&[slash, slash, b'.' as u16, slash])
        {
            raw
        } else if raw.starts_with(&[slash, slash]) {
            let mut prefixed: Vec<u16> = "\\\\?\\UNC\\".encode_utf16().collect();
            prefixed.extend_from_slice(&raw[2..]);
            prefixed
        } else {
            let mut prefixed: Vec<u16> = "\\\\?\\".encode_utf16().collect();
            prefixed.extend_from_slice(&raw);
            prefixed
        };
        result.push(0);
        Ok(result)
    }
    pub fn publish_no_replace(source: &Path, destination: &Path) -> Result<(), V2Error> {
        let source_name = wide(source)?;
        let destination_name = wide(destination)?;
        if unsafe { MoveFileExW(source_name.as_ptr(), destination_name.as_ptr(), 0x8) } == 0 {
            return Err(failure(
                "publish without overwrite",
                destination,
                std::io::Error::last_os_error(),
            ));
        }
        Ok(())
    }
    pub(super) fn raw_attributes(path: &Path) -> Result<u32, V2Error> {
        let name = wide(path)?;
        let value = unsafe { GetFileAttributesW(name.as_ptr()) };
        if value == u32::MAX {
            return Err(failure(
                "read attributes",
                path,
                std::io::Error::last_os_error(),
            ));
        }
        Ok(value)
    }
    /// REPARSE, ENCRYPTED, SPARSE: storage semantics a byte replacement cannot
    /// reproduce. COMPRESSED is inherited from the directory the stage is
    /// created in, so it survives on its own.
    pub(super) fn unreproducible_storage(value: u32) -> bool {
        value & (0x400 | 0x4000 | 0x200) != 0
    }
    pub fn attributes(path: &Path) -> Result<u32, V2Error> {
        let value = raw_attributes(path)?;
        // These attributes encode storage semantics that a plain byte replacement
        // cannot reproduce. Refuse rather than silently discard their meaning.
        if unreproducible_storage(value) {
            return Err(failure(
                "preserve attributes",
                path,
                "reparse/encrypted/sparse files require their storage-aware writer",
            ));
        }
        Ok(value & (0x1 | 0x2 | 0x4 | 0x20 | 0x100 | 0x1000 | 0x2000))
    }
    pub fn restore_attributes(path: &Path, attributes: u32) -> Result<(), V2Error> {
        let name = wide(path)?;
        if unsafe {
            SetFileAttributesW(
                name.as_ptr(),
                if attributes == 0 { 0x80 } else { attributes },
            )
        } == 0
        {
            return Err(failure(
                "restore attributes",
                path,
                std::io::Error::last_os_error(),
            ));
        }
        Ok(())
    }
    /// Grants only Modify to the owner of each object. A process that creates a
    /// file here keeps READ_CONTROL and WRITE_DAC as the owner, but never gains
    /// WRITE_OWNER. This is the shape of a sandbox or installer-made directory.
    #[cfg(test)]
    pub fn restrict_to_creator_modify(path: &Path) {
        #[link(name = "advapi32")]
        unsafe extern "system" {
            fn SetFileSecurityW(
                path: *const u16,
                information: u32,
                descriptor: *const c_void,
            ) -> i32;
            fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
                text: *const u16,
                revision: u32,
                descriptor: *mut *mut c_void,
                size: *mut u32,
            ) -> i32;
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn LocalFree(memory: *mut c_void) -> *mut c_void;
        }
        let sddl: Vec<u16> = "D:P(A;OICI;0x1301BF;;;OW)(A;OICI;0x1301BF;;;CO)\0"
            .encode_utf16()
            .collect();
        let mut descriptor: *mut c_void = std::ptr::null_mut();
        let mut size = 0u32;
        assert_ne!(
            unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl.as_ptr(),
                    1,
                    &mut descriptor,
                    &mut size,
                )
            },
            0
        );
        let name = wide(path).unwrap();
        let result = unsafe { SetFileSecurityW(name.as_ptr(), 4 | 0x8000_0000, descriptor) };
        unsafe {
            LocalFree(descriptor);
        }
        assert_ne!(result, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn store(root: &std::path::Path) -> crate::ledger::StorePaths {
        crate::ledger::store_for_in(&root.join("forge-data"), &root.to_string_lossy())
    }
    fn fixture(tag: &str) -> std::path::PathBuf {
        let root =
            std::env::temp_dir().join(format!("forge-metadata-{}-{tag}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn file_identity_distinguishes_different_files_with_identical_bytes() {
        let root = fixture("file-identity");
        let first = root.join("first.txt");
        let second = root.join("second.txt");
        std::fs::write(&first, b"same bytes").unwrap();
        std::fs::write(&second, b"same bytes").unwrap();

        let first_identity = file_identity(&first).unwrap();
        assert_eq!(first_identity, file_identity(&first).unwrap());
        assert_ne!(first_identity, file_identity(&second).unwrap());

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn publication_never_replaces_a_competing_destination() {
        let root = fixture("no-clobber");
        let source = root.join("staged");
        let target = root.join("target");
        std::fs::write(&source, b"planned").unwrap();
        std::fs::write(&target, b"competing").unwrap();
        assert!(publish_no_replace(&source, &target).is_err());
        assert_eq!(std::fs::read(&source).unwrap(), b"planned");
        assert_eq!(std::fs::read(&target).unwrap(), b"competing");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn windows_long_paths_publish_without_overwrite() {
        use std::os::windows::ffi::OsStrExt;
        let root = fixture("long-path");
        let store = store(&root);
        let mut nested = root.clone();
        for index in 0..4 {
            nested.push(format!("{index}-{}", "long-directory".repeat(5)));
        }
        std::fs::create_dir_all(&nested).unwrap();
        let source = nested.join("source.txt");
        let destination = nested.join("copy.txt");
        assert!(source.as_os_str().encode_wide().count() > 260);
        crate::ledger::atomic_write(&source, b"before").unwrap();
        let before = PreservedAttributes::capture(&source).unwrap();
        crate::ledger::atomic_write(&source, b"after").unwrap();
        assert_eq!(
            PreservedAttributes::capture(&source).unwrap().visible,
            before.visible
        );
        crate::ledger::copy_file_recorded(
            &store,
            &source,
            &destination,
            &crate::guard::sha256_hex(b"after"),
            |_, _, _| Ok(()),
        )
        .unwrap();
        assert_eq!(std::fs::read(&destination).unwrap(), b"after");
        assert_eq!(
            PreservedAttributes::capture(&destination).unwrap().visible,
            before.visible
        );
        let unc = windows::wide(Path::new(r"\\server\share\folder\file.txt")).unwrap();
        assert_eq!(
            unc,
            "\\\\?\\UNC\\server\\share\\folder\\file.txt\0"
                .encode_utf16()
                .collect::<Vec<_>>()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    fn restricted_fixture(tag: &str) -> std::path::PathBuf {
        let restricted = fixture(tag).join("restricted");
        std::fs::create_dir(&restricted).unwrap();
        windows::restrict_to_creator_modify(&restricted);
        restricted
    }

    /// The creator of a file in a Modify-only directory holds READ_CONTROL and
    /// WRITE_DAC as its owner, but never WRITE_OWNER. Copying there must not
    /// depend on privileges the caller cannot have.
    #[cfg(windows)]
    #[test]
    fn copy_succeeds_in_a_directory_that_grants_only_modify() {
        let restricted = restricted_fixture("modify-only-copy");
        let root = restricted.parent().unwrap().to_path_buf();
        let store = store(&root);
        let source = restricted.join("source.txt");
        std::fs::write(&source, b"before").unwrap();
        let destination = restricted.join("copy.txt");
        crate::ledger::copy_file_recorded(
            &store,
            &source,
            &destination,
            &crate::guard::sha256_hex(b"before"),
            |_, _, _| Ok(()),
        )
        .unwrap();
        assert_eq!(std::fs::read(&destination).unwrap(), b"before");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn atomic_write_succeeds_in_a_directory_that_grants_only_modify() {
        let restricted = restricted_fixture("modify-only-write");
        let root = restricted.parent().unwrap().to_path_buf();
        let target = restricted.join("target.txt");
        std::fs::write(&target, b"before").unwrap();
        crate::ledger::atomic_write(&target, b"after").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"after");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Compression is a directory-level default: a staged sibling created in the
    /// same compressed directory is compressed already, so refusing the target
    /// protected nothing and blocked every write in such a tree.
    #[cfg(windows)]
    #[test]
    fn a_compressed_file_is_replaced_instead_of_refused() {
        let root = fixture("compressed");
        let path = root.join("notes.txt");
        std::fs::write(&path, b"before").unwrap();
        let compressed = std::process::Command::new("compact")
            .arg("/c")
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            compressed.status.success(),
            "compact /c failed: {}",
            String::from_utf8_lossy(&compressed.stderr)
        );
        // Without this the case proves nothing: the fixture must really carry
        // the attribute the old guard rejected.
        assert_ne!(windows::raw_attributes(&path).unwrap() & 0x800, 0);
        crate::ledger::atomic_write(&path, b"after").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"after");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The attributes left in the refusal are the ones a byte copy cannot bring
    /// back; compression is not one of them.
    #[cfg(windows)]
    #[test]
    fn only_unreproducible_storage_attributes_are_refused() {
        for (mask, refused) in [
            (0x400, true),  // REPARSE
            (0x4000, true), // ENCRYPTED
            (0x200, true),  // SPARSE
            (0x400 | 0x4000 | 0x200, true),
            (0x800, false), // COMPRESSED
            (0x800 | 0x20, false),
            (0x0, false),
        ] {
            assert_eq!(
                windows::unreproducible_storage(mask),
                refused,
                "attribute mask {mask:#x}"
            );
        }
    }

    /// Readonly is the one attribute a copy must carry: the new file is a
    /// different object, so it cannot inherit the source's protection.
    #[cfg(windows)]
    #[test]
    fn visible_attributes_survive_a_copy_into_a_modify_only_directory() {
        let restricted = restricted_fixture("modify-only-attrs");
        let root = restricted.parent().unwrap().to_path_buf();
        let store = store(&root);
        let source = restricted.join("source.txt");
        std::fs::write(&source, b"before").unwrap();
        windows::restore_attributes(&source, 0x1 | 0x2).unwrap();
        let destination = restricted.join("copy.txt");
        crate::ledger::copy_file_recorded(
            &store,
            &source,
            &destination,
            &crate::guard::sha256_hex(b"before"),
            |_, _, _| Ok(()),
        )
        .unwrap();
        // ARCHIVE is a "modified since backup" marker that any write sets again;
        // only the configured bits are part of this contract.
        assert_eq!(
            windows::attributes(&destination).unwrap() & (0x1 | 0x2),
            0x1 | 0x2
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
