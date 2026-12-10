use std::path::PathBuf;

/// Cross-platform filesystem change event produced by `ReadDirectoryChangesW` on Windows
/// (or passed directly in tests / live overlay updates).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WatchEvent {
    Created(PathBuf),
    Modified(PathBuf),
    Deleted(PathBuf),
    Renamed { old: PathBuf, new: PathBuf },
    RescanNeeded,
}

#[cfg(any(windows, test))]
pub(crate) fn parse_file_notify_information(buf: &[u8]) -> Vec<WatchEvent> {
    const FILE_ACTION_ADDED: u32 = 0x0000_0001;
    const FILE_ACTION_REMOVED: u32 = 0x0000_0002;
    const FILE_ACTION_MODIFIED: u32 = 0x0000_0003;
    const FILE_ACTION_RENAMED_OLD_NAME: u32 = 0x0000_0004;
    const FILE_ACTION_RENAMED_NEW_NAME: u32 = 0x0000_0005;

    let mut events = Vec::new();
    let mut pending_rename_old: Option<PathBuf> = None;
    let mut offset = 0_usize;

    loop {
        if offset + 12 > buf.len() {
            break;
        }
        let next_entry = u32::from_le_bytes(buf[offset..offset + 4].try_into().unwrap()) as usize;
        let action = u32::from_le_bytes(buf[offset + 4..offset + 8].try_into().unwrap());
        let name_bytes =
            u32::from_le_bytes(buf[offset + 8..offset + 12].try_into().unwrap()) as usize;
        let name_start = offset + 12;
        let name_end = name_start.saturating_add(name_bytes).min(buf.len());
        let mut units = Vec::with_capacity(name_bytes / 2);
        for chunk in buf[name_start..name_end].chunks_exact(2) {
            units.push(u16::from_le_bytes([chunk[0], chunk[1]]));
        }
        let rel_path = PathBuf::from(String::from_utf16_lossy(&units));

        match action {
            FILE_ACTION_ADDED => {
                if let Some(old) = pending_rename_old.take() {
                    events.push(WatchEvent::Deleted(old));
                }
                events.push(WatchEvent::Created(rel_path));
            }
            FILE_ACTION_REMOVED => {
                if let Some(old) = pending_rename_old.take() {
                    events.push(WatchEvent::Deleted(old));
                }
                events.push(WatchEvent::Deleted(rel_path));
            }
            FILE_ACTION_MODIFIED => {
                if let Some(old) = pending_rename_old.take() {
                    events.push(WatchEvent::Deleted(old));
                }
                events.push(WatchEvent::Modified(rel_path));
            }
            FILE_ACTION_RENAMED_OLD_NAME => {
                if let Some(prev) = pending_rename_old.replace(rel_path) {
                    events.push(WatchEvent::Deleted(prev));
                }
            }
            FILE_ACTION_RENAMED_NEW_NAME => {
                if let Some(old) = pending_rename_old.take() {
                    events.push(WatchEvent::Renamed { old, new: rel_path });
                } else {
                    events.push(WatchEvent::Created(rel_path));
                }
            }
            _ => {}
        }

        if next_entry == 0 {
            break;
        }
        offset = offset.saturating_add(next_entry);
    }

    if let Some(old) = pending_rename_old {
        events.push(WatchEvent::Deleted(old));
    }
    events
}

#[cfg(windows)]
pub mod live {
    use super::{WatchEvent, parse_file_notify_information};
    use std::ffi::c_void;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread::{self, JoinHandle};

    type Handle = *mut c_void;
    const INVALID_HANDLE_VALUE: Handle = -1_isize as Handle;
    const WAIT_OBJECT_0: u32 = 0;
    const WAIT_TIMEOUT: u32 = 258;
    const WAIT_FAILED: u32 = u32::MAX;
    const FILE_NOTIFY_CHANGE_FILE_NAME: u32 = 0x0000_0001;
    const FILE_NOTIFY_CHANGE_DIR_NAME: u32 = 0x0000_0002;
    const FILE_NOTIFY_CHANGE_ATTRIBUTES: u32 = 0x0000_0004;
    const FILE_NOTIFY_CHANGE_SIZE: u32 = 0x0000_0008;
    const FILE_NOTIFY_CHANGE_LAST_WRITE: u32 = 0x0000_0010;
    const FILE_NOTIFY_CHANGE_CREATION: u32 = 0x0000_0040;

    const FILE_LIST_DIRECTORY: u32 = 0x0000_0001;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const FILE_SHARE_DELETE: u32 = 0x0000_0004;
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const ERROR_NOTIFY_ENUM_DIR: i32 = 1022;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn FindFirstChangeNotificationW(
            path_name: *const u16,
            watch_subtree: i32,
            notify_filter: u32,
        ) -> Handle;
        fn FindNextChangeNotification(change_handle: Handle) -> i32;
        fn FindCloseChangeNotification(change_handle: Handle) -> i32;
        fn WaitForSingleObject(handle: Handle, milliseconds: u32) -> u32;
        fn CreateFileW(
            file_name: *const u16,
            desired_access: u32,
            share_mode: u32,
            security_attributes: *mut c_void,
            creation_disposition: u32,
            flags_and_attributes: u32,
            template_file: Handle,
        ) -> Handle;
        fn ReadDirectoryChangesW(
            directory: Handle,
            buffer: *mut c_void,
            buffer_length: u32,
            watch_subtree: i32,
            notify_filter: u32,
            bytes_returned: *mut u32,
            overlapped: *mut c_void,
            completion_routine: *mut c_void,
        ) -> i32;
        fn CancelIoEx(file: Handle, overlapped: *mut c_void) -> i32;
        fn CloseHandle(object: Handle) -> i32;
    }

    pub struct ChangeNotification(Handle);

    impl ChangeNotification {
        pub fn open(root: &Path) -> io::Result<Self> {
            let mut wide = root.as_os_str().encode_wide().collect::<Vec<_>>();
            wide.push(0);
            let filter = FILE_NOTIFY_CHANGE_FILE_NAME
                | FILE_NOTIFY_CHANGE_DIR_NAME
                | FILE_NOTIFY_CHANGE_ATTRIBUTES
                | FILE_NOTIFY_CHANGE_SIZE
                | FILE_NOTIFY_CHANGE_LAST_WRITE
                | FILE_NOTIFY_CHANGE_CREATION;
            let handle = unsafe { FindFirstChangeNotificationW(wide.as_ptr(), 1, filter) };
            if handle == INVALID_HANDLE_VALUE {
                Err(io::Error::last_os_error())
            } else {
                Ok(Self(handle))
            }
        }

        pub fn poll_changed(&self) -> io::Result<bool> {
            match unsafe { WaitForSingleObject(self.0, 0) } {
                WAIT_TIMEOUT => Ok(false),
                WAIT_OBJECT_0 => {
                    if unsafe { FindNextChangeNotification(self.0) } == 0 {
                        Err(io::Error::last_os_error())
                    } else {
                        Ok(true)
                    }
                }
                WAIT_FAILED => Err(io::Error::last_os_error()),
                value => Err(io::Error::other(format!(
                    "unexpected WaitForSingleObject result: {value}"
                ))),
            }
        }
    }

    impl Drop for ChangeNotification {
        fn drop(&mut self) {
            unsafe {
                FindCloseChangeNotification(self.0);
            }
        }
    }

    struct DirHandle(usize);

    impl DirHandle {
        fn raw(&self) -> Handle {
            self.0 as Handle
        }
    }

    impl Drop for DirHandle {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.raw());
            }
        }
    }

    /// Precision `ReadDirectoryChangesW` watcher running on a dedicated background thread.
    /// Captures exact Created / Modified / Deleted / Renamed events without scanning the tree.
    pub struct DirectoryChangesWatcher {
        handle_raw: usize,
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    impl DirectoryChangesWatcher {
        pub fn start<F>(root: &Path, mut on_batch: F) -> io::Result<Self>
        where
            F: FnMut(Vec<WatchEvent>) + Send + 'static,
        {
            let mut wide = root.as_os_str().encode_wide().collect::<Vec<_>>();
            wide.push(0);
            let handle = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    FILE_LIST_DIRECTORY,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    std::ptr::null_mut(),
                    OPEN_EXISTING,
                    FILE_FLAG_BACKUP_SEMANTICS,
                    std::ptr::null_mut(),
                )
            };
            if handle == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }

            let handle_raw = handle as usize;
            let stop = Arc::new(AtomicBool::new(false));
            let stop_worker = Arc::clone(&stop);
            let dir_holder = DirHandle(handle_raw);

            let thread = thread::spawn(move || {
                let _guard = dir_holder;
                let mut buf = vec![0_u8; 64 * 1024];
                let filter = FILE_NOTIFY_CHANGE_FILE_NAME
                    | FILE_NOTIFY_CHANGE_DIR_NAME
                    | FILE_NOTIFY_CHANGE_SIZE
                    | FILE_NOTIFY_CHANGE_LAST_WRITE
                    | FILE_NOTIFY_CHANGE_CREATION;

                while !stop_worker.load(Ordering::Acquire) {
                    let mut bytes_returned = 0_u32;
                    let ok = unsafe {
                        ReadDirectoryChangesW(
                            _guard.raw(),
                            buf.as_mut_ptr() as *mut c_void,
                            buf.len() as u32,
                            1,
                            filter,
                            &mut bytes_returned,
                            std::ptr::null_mut(),
                            std::ptr::null_mut(),
                        )
                    };
                    if stop_worker.load(Ordering::Acquire) {
                        break;
                    }
                    if ok == 0 {
                        let err = io::Error::last_os_error();
                        if err.raw_os_error() == Some(ERROR_NOTIFY_ENUM_DIR) {
                            on_batch(vec![WatchEvent::RescanNeeded]);
                            continue;
                        }
                        break;
                    }
                    if bytes_returned == 0 {
                        on_batch(vec![WatchEvent::RescanNeeded]);
                        continue;
                    }
                    let events = parse_file_notify_information(&buf[..bytes_returned as usize]);
                    if !events.is_empty() {
                        on_batch(events);
                    }
                }
            });

            Ok(Self {
                handle_raw,
                stop,
                thread: Some(thread),
            })
        }
    }

    impl Drop for DirectoryChangesWatcher {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            unsafe {
                CancelIoEx(self.handle_raw as Handle, std::ptr::null_mut());
            }
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
        }
    }

    pub fn normalize_watch_path(p: &Path) -> PathBuf {
        let s = p.to_string_lossy();
        if s.contains('\\') {
            PathBuf::from(s.replace('\\', "/"))
        } else {
            p.to_path_buf()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_notify_record(
        out: &mut Vec<u8>,
        action: u32,
        name_utf16: &str,
        has_next: bool,
    ) {
        let wide: Vec<u16> = name_utf16.encode_utf16().collect();
        let name_bytes = (wide.len() * 2) as u32;
        let raw_len = 12 + name_bytes as usize;
        let aligned_len = (raw_len + 3) & !3;
        let next_offset = if has_next { aligned_len as u32 } else { 0 };
        out.extend_from_slice(&next_offset.to_le_bytes());
        out.extend_from_slice(&action.to_le_bytes());
        out.extend_from_slice(&name_bytes.to_le_bytes());
        for u in wide {
            out.extend_from_slice(&u.to_le_bytes());
        }
        while out.len() % 4 != 0 {
            out.push(0);
        }
    }

    #[test]
    fn parses_file_notify_information_create_rename_modify_delete() {
        let mut buf = Vec::new();
        push_notify_record(&mut buf, 1, "src\\new_file.rs", true);
        push_notify_record(&mut buf, 4, "docs\\old.docx", true);
        push_notify_record(&mut buf, 5, "docs\\renamed.docx", true);
        push_notify_record(&mut buf, 3, "notes.txt", true);
        push_notify_record(&mut buf, 2, "obsolete.log", false);

        let events = parse_file_notify_information(&buf);
        assert_eq!(
            events,
            vec![
                WatchEvent::Created(PathBuf::from("src\\new_file.rs")),
                WatchEvent::Renamed {
                    old: PathBuf::from("docs\\old.docx"),
                    new: PathBuf::from("docs\\renamed.docx"),
                },
                WatchEvent::Modified(PathBuf::from("notes.txt")),
                WatchEvent::Deleted(PathBuf::from("obsolete.log")),
            ]
        );
    }
}
