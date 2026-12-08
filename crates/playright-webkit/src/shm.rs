use std::ffi::CString;
use std::sync::atomic::{AtomicUsize, Ordering};

use playright_engine::EngineError;
use tokio::sync::{Mutex, MutexGuard};

pub const SHM_SLOT_COUNT: usize = 4;
pub const SHM_SLOT_BYTES: usize = 32 * 1024 * 1024;

pub struct MappedSlot {
    ptr: *mut libc::c_void,
}

unsafe impl Send for MappedSlot {}
unsafe impl Sync for MappedSlot {}

impl Drop for MappedSlot {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.ptr, SHM_SLOT_BYTES);
        }
    }
}

pub struct ShmRingReader {
    slots: [Mutex<Option<MappedSlot>>; SHM_SLOT_COUNT],
    next_slot: AtomicUsize,
}

impl Default for ShmRingReader {
    fn default() -> Self {
        Self::new()
    }
}

impl ShmRingReader {
    pub fn new() -> Self {
        Self {
            slots: [
                Mutex::new(None),
                Mutex::new(None),
                Mutex::new(None),
                Mutex::new(None),
            ],
            next_slot: AtomicUsize::new(0),
        }
    }

    /// Selects the next ring slot in round-robin order (`0..SHM_SLOT_COUNT`).
    pub fn next_slot_index(&self) -> usize {
        self.next_slot.fetch_add(1, Ordering::Relaxed) % SHM_SLOT_COUNT
    }

    /// Acquires the exclusive lock for a specific SHM slot BEFORE requesting a write into it.
    pub async fn lock_slot(&self, slot_idx: usize) -> MutexGuard<'_, Option<MappedSlot>> {
        self.slots[slot_idx % SHM_SLOT_COUNT].lock().await
    }

    /// Maps `shm_name` if not yet mapped (closing `fd` and unlinking the kernel SHM entry
    /// immediately while both writer and reader retain live `MAP_SHARED` mappings) and copies
    /// `byte_len` bytes into an owned `Vec<u8>`.
    pub fn read_locked_slot(
        slot_guard: &mut Option<MappedSlot>,
        shm_name: &str,
        byte_len: usize,
    ) -> Result<Vec<u8>, EngineError> {
        if byte_len == 0 || byte_len > SHM_SLOT_BYTES {
            return Err(EngineError::Internal(format!(
                "snapshot buffer size {byte_len} invalid for shm slot capacity {SHM_SLOT_BYTES}"
            )));
        }

        if slot_guard.is_none() {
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
            unsafe {
                libc::close(fd);
            }
            if ptr == libc::MAP_FAILED {
                let err = std::io::Error::last_os_error();
                return Err(EngineError::Internal(format!(
                    "mmap({shm_name}) failed: {err}"
                )));
            }
            // Eagerly unlink the kernel name entry so crash/SIGKILL cannot leak 128 MB SHM;
            // both Swift writer and Rust reader already hold live MAP_SHARED mappings.
            unsafe {
                libc::shm_unlink(cname.as_ptr());
            }
            *slot_guard = Some(MappedSlot { ptr });
        }

        let slot = slot_guard
            .as_ref()
            .ok_or_else(|| EngineError::Internal("missing mapped shm slot".into()))?;
        let mut out = vec![0u8; byte_len];
        unsafe {
            std::ptr::copy_nonoverlapping(slot.ptr as *const u8, out.as_mut_ptr(), byte_len);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn shm_open_excl_mmap_and_eager_unlink_work_on_darwin() {
        let name = format!("/prwk_t_{}", std::process::id());
        let cname = CString::new(name.as_str()).unwrap();
        unsafe {
            libc::shm_unlink(cname.as_ptr());
        }
        let writer_fd = unsafe {
            libc::shm_open(
                cname.as_ptr(),
                libc::O_CREAT | libc::O_EXCL | libc::O_RDWR,
                0o600,
            )
        };
        assert!(writer_fd >= 0, "shm_open O_CREAT|O_EXCL failed: {}", std::io::Error::last_os_error());
        assert_eq!(unsafe { libc::ftruncate(writer_fd, SHM_SLOT_BYTES as libc::off_t) }, 0);
        let writer_ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                SHM_SLOT_BYTES,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                writer_fd,
                0,
            )
        };
        assert_ne!(writer_ptr, libc::MAP_FAILED);
        unsafe {
            libc::close(writer_fd);
            std::ptr::copy_nonoverlapping(b"ABCD".as_ptr(), writer_ptr as *mut u8, 4);
        }

        let reader = ShmRingReader::new();
        let mut guard = reader.lock_slot(0).await;
        let first = ShmRingReader::read_locked_slot(&mut guard, &name, 4).unwrap();
        assert_eq!(&first, b"ABCD");

        // Second shm_open after eager unlink must fail with ENOENT.
        let second_fd = unsafe { libc::shm_open(cname.as_ptr(), libc::O_RDONLY, 0) };
        assert!(second_fd < 0);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ENOENT)
        );

        // Writer mapping continues propagating updates into already-mapped reader!
        unsafe {
            std::ptr::copy_nonoverlapping(b"WXYZ".as_ptr(), writer_ptr as *mut u8, 4);
        }
        let second = ShmRingReader::read_locked_slot(&mut guard, &name, 4).unwrap();
        assert_eq!(&second, b"WXYZ");

        unsafe {
            libc::munmap(writer_ptr, SHM_SLOT_BYTES);
        }
    }
}
