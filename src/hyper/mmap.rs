use std::fs::File;
use std::io;
use std::path::Path;


// ---------------------------------------------------------------------------
// Zero-dependency OS mmap wrapper (Linux/Unix & Windows)
// ---------------------------------------------------------------------------

pub struct MmapView {
    ptr: *const u8,
    len: usize,
    #[cfg(windows)]
    mapping_handle: *mut core::ffi::c_void,
}

// SAFETY: MmapView owns an immutable read-only OS memory mapping.
unsafe impl Send for MmapView {}
unsafe impl Sync for MmapView {}

impl MmapView {
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len() as usize;
        if len == 0 {
            return Ok(Self {
                ptr: std::ptr::NonNull::dangling().as_ptr(),
                len: 0,
                #[cfg(windows)]
                mapping_handle: std::ptr::null_mut(),
            });
        }
        Self::from_file(&file, len)
    }

    #[cfg(unix)]
    fn from_file(file: &File, len: usize) -> io::Result<Self> {
        use std::os::unix::io::AsRawFd;
        const PROT_READ: i32 = 1;
        const MAP_PRIVATE: i32 = 2;
        const MADV_SEQUENTIAL: i32 = 2;
        const MAP_FAILED: *mut core::ffi::c_void = !0usize as *mut core::ffi::c_void;

        unsafe extern "C" {
            fn mmap(
                addr: *mut core::ffi::c_void,
                length: usize,
                prot: i32,
                flags: i32,
                fd: i32,
                offset: i64,
            ) -> *mut core::ffi::c_void;
            fn madvise(addr: *mut core::ffi::c_void, length: usize, advice: i32) -> i32;
        }

        // SAFETY: Valid fd and positive length; read-only private mapping.
        let ptr = unsafe {
            mmap(
                std::ptr::null_mut(),
                len,
                PROT_READ,
                MAP_PRIVATE,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr == MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: Best-effort hint on valid mapping.
        unsafe {
            let _ = madvise(ptr, len, MADV_SEQUENTIAL);
        }
        Ok(Self {
            ptr: ptr as *const u8,
            len,
        })
    }

    #[cfg(windows)]
    fn from_file(file: &File, len: usize) -> io::Result<Self> {
        use std::os::windows::io::AsRawHandle;
        const PAGE_READONLY: u32 = 0x02;
        const FILE_MAP_READ: u32 = 0x04;

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CreateFileMappingW(
                hfile: *mut core::ffi::c_void,
                attrs: *const core::ffi::c_void,
                protect: u32,
                max_high: u32,
                max_low: u32,
                name: *const u16,
            ) -> *mut core::ffi::c_void;
            fn MapViewOfFile(
                hmapping: *mut core::ffi::c_void,
                access: u32,
                off_high: u32,
                off_low: u32,
                bytes: usize,
            ) -> *mut core::ffi::c_void;
            fn CloseHandle(handle: *mut core::ffi::c_void) -> i32;
        }

        // SAFETY: Valid file handle and read-only mapping.
        let mapping = unsafe {
            CreateFileMappingW(
                file.as_raw_handle(),
                std::ptr::null(),
                PAGE_READONLY,
                0,
                0,
                std::ptr::null(),
            )
        };
        if mapping.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: Valid mapping handle.
        let ptr = unsafe { MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, len) };
        if ptr.is_null() {
            let err = io::Error::last_os_error();
            unsafe {
                CloseHandle(mapping);
            }
            return Err(err);
        }
        Ok(Self {
            ptr: ptr as *const u8,
            len,
            mapping_handle: mapping,
        })
    }

    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        if self.len == 0 {
            &[]
        } else {
            // SAFETY: Mapping is valid and immutable for `self.len` bytes until Drop.
            unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
        }
    }
}

impl Drop for MmapView {
    fn drop(&mut self) {
        if self.len == 0 {
            return;
        }
        #[cfg(unix)]
        {
            unsafe extern "C" {
                fn munmap(addr: *mut core::ffi::c_void, length: usize) -> i32;
            }
            // SAFETY: `self.ptr` and `self.len` came from `mmap`.
            unsafe {
                let _ = munmap(self.ptr as *mut core::ffi::c_void, self.len);
            }
        }
        #[cfg(windows)]
        {
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn UnmapViewOfFile(base: *const core::ffi::c_void) -> i32;
                fn CloseHandle(handle: *mut core::ffi::c_void) -> i32;
            }
            // SAFETY: Handles came from MapViewOfFile / CreateFileMappingW.
            unsafe {
                let _ = UnmapViewOfFile(self.ptr as *const core::ffi::c_void);
                if !self.mapping_handle.is_null() {
                    let _ = CloseHandle(self.mapping_handle);
                }
            }
        }
    }
}
