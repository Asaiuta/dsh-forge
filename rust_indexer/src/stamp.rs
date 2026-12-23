use std::path::Path;

#[cfg(windows)]
pub fn change(path: &Path) -> Option<i128> {
    use std::ffi::c_void;
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};

    #[repr(C)]
    #[derive(Default)]
    struct BasicInfo {
        creation: i64,
        access: i64,
        write: i64,
        change: i64,
        attributes: u32,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetFileInformationByHandleEx(
            handle: *mut c_void,
            class: u32,
            info: *mut c_void,
            len: u32,
        ) -> i32;
    }
    const FILE_READ_ATTRIBUTES: u32 = 0x0080;
    const FILE_BASIC_INFO: u32 = 0;
    let file = std::fs::File::options()
        .access_mode(FILE_READ_ATTRIBUTES)
        .open(path)
        .ok()?;
    let mut basic = BasicInfo::default();
    // SAFETY: the open handle and the correctly sized FILE_BASIC_INFO outlive the call.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FILE_BASIC_INFO,
            std::ptr::from_mut(&mut basic).cast(),
            std::mem::size_of::<BasicInfo>() as u32,
        )
    };
    (ok != 0 && basic.change > 0).then_some(i128::from(basic.change))
}

#[cfg(unix)]
pub fn change(path: &Path) -> Option<i128> {
    use std::os::unix::fs::MetadataExt;
    let meta = path.metadata().ok()?;
    Some(i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec()))
}

#[cfg(not(any(windows, unix)))]
pub fn change(_: &Path) -> Option<i128> {
    None
}
