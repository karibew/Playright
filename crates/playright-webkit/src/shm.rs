use std::collections::HashMap;
use std::ffi::CString;

use playright_engine::EngineError;

pub const SHM_SLOT_BYTES: usize = 32 * 1024 * 1024;

struct MappedSlot {
    fd: libc::c_int,
    ptr: *mut libc::c_void,
}

unsafe impl Send for MappedSlot {}
unsafe impl Sync for MappedSlot {}

impl Drop for MappedSlot {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.ptr, SHM_SLOT_BYTES);
            libc::close(self.fd);
        }
    }
}

pub struct ShmRingReader {
    mapped: HashMap<String, MappedSlot>,
}

impl ShmRingReader {
    pub fn new() -> Self {
        Self {
            mapped: HashMap::new(),
        }
    }

    pub fn read_rgba(&mut self, shm_name: &str, byte_len: usize) -> Result<Vec<u8>, EngineError> {
        if byte_len > SHM_SLOT_BYTES {
            return Err(EngineError::Internal(format!(
                "snapshot buffer size {byte_len} exceeds shm slot capacity {SHM_SLOT_BYTES}"
            )));
        }

        if !self.mapped.contains_key(shm_name) {
            let cname = CString::new(shm_name)
                .map_err(|_| EngineError::Internal("invalid shm name".into()))?;
            let fd = unsafe { libc::shm_open(cname.as_ptr(), libc::O_RDONLY, 0) };
            if fd < 0 {
                return Err(EngineError::Internal(format!(
                    "shm_open({shm_name}) failed: {}",
                    std::io::Error::last_os_error()
                )));
            }
            let ptr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    SHM_SLOT_BYTES,
                    libc::PROT_READ,
                    libc::MAP_SHARED,
                    fd,
                    0,
                )
            };
            if ptr == libc::MAP_FAILED {
                let err = std::io::Error::last_os_error();
                unsafe { libc::close(fd) };
                return Err(EngineError::Internal(format!(
                    "mmap({shm_name}) failed: {err}"
                )));
            }
            self.mapped
                .insert(shm_name.to_string(), MappedSlot { fd, ptr });
        }

        let slot = &self.mapped[shm_name];
        let mut out = vec![0u8; byte_len];
        unsafe {
            let src = std::slice::from_raw_parts(slot.ptr as *const u8, byte_len);
            out.copy_from_slice(src);
        }
        Ok(out)
    }
}
