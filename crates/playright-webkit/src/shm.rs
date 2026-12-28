use std::ffi::CString;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use playright_engine::EngineError;
#[cfg(test)]
use tokio::sync::MutexGuard;
use tokio::sync::{Mutex, OwnedMutexGuard};

pub const SHM_SLOT_COUNT: usize = 4;
pub const SHM_SLOT_BYTES: usize = 32 * 1024 * 1024;
const SHM_NAME_PREFIX: &str = "/prwk_";

fn is_valid_shm_name(shm_name: &str) -> bool {
    shm_name.starts_with(SHM_NAME_PREFIX)
        && shm_name.len() > SHM_NAME_PREFIX.len()
        && !shm_name[1..].contains('/')
        && !shm_name.contains("..")
}

pub struct MappedSlot {
    ptr: *mut libc::c_void,
}

unsafe impl Send for MappedSlot {}
unsafe impl Sync for MappedSlot {}

impl MappedSlot {
    /// Returns a zero-copy read-only view of the first `byte_len` bytes in this mapped SHM slot.
    pub fn as_slice(&self, byte_len: usize) -> Result<&[u8], EngineError> {
        if byte_len == 0 || byte_len > SHM_SLOT_BYTES {
            return Err(EngineError::Internal(format!(
                "snapshot buffer size {byte_len} invalid for shm slot capacity {SHM_SLOT_BYTES}"
            )));
        }
        // SAFETY: `self.ptr` is a valid, non-null `MAP_SHARED` `PROT_READ` mapping of
        // `SHM_SLOT_BYTES` bytes that remains mapped until `MappedSlot::drop`.
        // `byte_len` is strictly bounded to `1..=SHM_SLOT_BYTES`.
        Ok(unsafe { std::slice::from_raw_parts(self.ptr as *const u8, byte_len) })
    }
}

impl Drop for MappedSlot {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.ptr, SHM_SLOT_BYTES);
        }
    }
}

pub struct ShmRingReader {
    slots: [Arc<Mutex<Option<MappedSlot>>>; SHM_SLOT_COUNT],
    retired: [AtomicBool; SHM_SLOT_COUNT],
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
                Arc::new(Mutex::new(None)),
                Arc::new(Mutex::new(None)),
                Arc::new(Mutex::new(None)),
                Arc::new(Mutex::new(None)),
            ],
            retired: [
                AtomicBool::new(false),
                AtomicBool::new(false),
                AtomicBool::new(false),
                AtomicBool::new(false),
            ],
            next_slot: AtomicUsize::new(0),
        }
    }

    /// Permanently retires `slot_idx` so a late/cancelled helper snapshot callback can never
    /// race against a subsequent zero-copy `&[u8]` borrow of that ring slot.
    pub fn retire_slot(&self, slot_idx: usize) {
        self.retired[slot_idx % SHM_SLOT_COUNT].store(true, Ordering::Release);
    }

    pub fn is_slot_retired(&self, slot_idx: usize) -> bool {
        self.retired[slot_idx % SHM_SLOT_COUNT].load(Ordering::Acquire)
    }

    /// Selects the next ring slot in round-robin order (`0..SHM_SLOT_COUNT`).
    pub fn next_slot_index(&self) -> usize {
        self.next_slot.fetch_add(1, Ordering::Relaxed) % SHM_SLOT_COUNT
    }

    /// Acquires the exclusive lock for a specific SHM slot BEFORE requesting a write into it.
    #[cfg(test)]
    pub async fn lock_slot(&self, slot_idx: usize) -> MutexGuard<'_, Option<MappedSlot>> {
        self.slots[slot_idx % SHM_SLOT_COUNT].lock().await
    }

    /// Acquires an owned (`'static + Send`) exclusive lock for a specific SHM slot so zero-copy
    /// encoding can run on `tokio::task::spawn_blocking` while keeping the slot locked.
    pub async fn lock_slot_owned(&self, slot_idx: usize) -> OwnedMutexGuard<Option<MappedSlot>> {
        Arc::clone(&self.slots[slot_idx % SHM_SLOT_COUNT])
            .lock_owned()
            .await
    }

    /// Acquires an owned exclusive lock on the next non-retired SHM slot, returning `None` if
    /// all slots have been retired due to prior cancelled/timed-out snapshot calls.
    pub async fn lock_unretired_slot_owned(
        &self,
    ) -> Option<(usize, OwnedMutexGuard<Option<MappedSlot>>)> {
        let start = self.next_slot_index();
        for offset in 0..SHM_SLOT_COUNT {
            let idx = (start + offset) % SHM_SLOT_COUNT;
            if self.is_slot_retired(idx) {
                continue;
            }
            let guard = self.lock_slot_owned(idx).await;
            if !self.is_slot_retired(idx) {
                return Some((idx, guard));
            }
        }
        None
    }

    fn ensure_mapped_slot<'a>(
        slot_guard: &'a mut Option<MappedSlot>,
        shm_name: &str,
        byte_len: usize,
    ) -> Result<&'a MappedSlot, EngineError> {
        if byte_len == 0 || byte_len > SHM_SLOT_BYTES {
            return Err(EngineError::Internal(format!(
                "snapshot buffer size {byte_len} invalid for shm slot capacity {SHM_SLOT_BYTES}"
            )));
        }

        if slot_guard.is_none() {
            if !is_valid_shm_name(shm_name) {
                return Err(EngineError::Internal(format!(
                    "refusing invalid shm name `{shm_name}` (must start with `{SHM_NAME_PREFIX}`)"
                )));
            }
            let cname = CString::new(shm_name)
                .map_err(|_| EngineError::Internal("invalid shm name".into()))?;
            let fd = unsafe { libc::shm_open(cname.as_ptr(), libc::O_RDONLY, 0) };
            if fd < 0 {
                return Err(EngineError::Internal(format!(
                    "shm_open({shm_name}) failed: {}",
                    std::io::Error::last_os_error()
                )));
            }
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            let fstat_rc = unsafe { libc::fstat(fd, &mut st) };
            if fstat_rc != 0 || st.st_size < SHM_SLOT_BYTES as libc::off_t {
                let err = std::io::Error::last_os_error();
                let actual_size = st.st_size;
                unsafe {
                    libc::close(fd);
                }
                return Err(EngineError::Internal(format!(
                    "shm segment {shm_name} size {actual_size} below required {SHM_SLOT_BYTES} (fstat rc={fstat_rc}, err={err})"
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

        slot_guard
            .as_ref()
            .ok_or_else(|| EngineError::Internal("missing mapped shm slot".into()))
    }

    /// Maps `shm_name` if not yet mapped (closing `fd` and unlinking the kernel SHM entry
    /// immediately while both writer and reader retain live `MAP_SHARED` mappings) and returns
    /// a zero-copy `&[u8]` slice borrowing the locked slot guard.
    ///
    /// Holding the returned slice keeps `slot_guard` borrowed so no concurrent writer can
    /// reuse the ring slot and `MappedSlot::drop` cannot unmap the memory while in use.
    pub fn borrow_locked_slot<'a>(
        slot_guard: &'a mut Option<MappedSlot>,
        shm_name: &str,
        byte_len: usize,
    ) -> Result<&'a [u8], EngineError> {
        let slot = Self::ensure_mapped_slot(slot_guard, shm_name, byte_len)?;
        slot.as_slice(byte_len)
    }

    /// Maps `shm_name` if not yet mapped (closing `fd` and unlinking the kernel SHM entry
    /// immediately while both writer and reader retain live `MAP_SHARED` mappings) and copies
    /// `byte_len` bytes into an owned `Vec<u8>`.
    pub fn read_locked_slot(
        slot_guard: &mut Option<MappedSlot>,
        shm_name: &str,
        byte_len: usize,
    ) -> Result<Vec<u8>, EngineError> {
        Ok(Self::borrow_locked_slot(slot_guard, shm_name, byte_len)?.to_vec())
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

    #[tokio::test]
    async fn borrow_locked_slot_is_zero_copy_and_enforces_bounds() {
        let name = format!("/prwk_zc_{}", std::process::id());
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
        assert!(writer_fd >= 0);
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
            std::ptr::copy_nonoverlapping(b"RGBA1234".as_ptr(), writer_ptr as *mut u8, 8);
        }

        let reader = ShmRingReader::new();
        let mut guard = reader.lock_slot(1).await;

        // Bounds checks reject 0 and > SHM_SLOT_BYTES before mapping.
        assert!(ShmRingReader::borrow_locked_slot(&mut guard, &name, 0).is_err());
        assert!(ShmRingReader::borrow_locked_slot(&mut guard, &name, SHM_SLOT_BYTES + 1).is_err());

        // Zero-copy borrow points directly into the mapped slot without allocating.
        let (ptr_a, bytes_a) = {
            let slice = ShmRingReader::borrow_locked_slot(&mut guard, &name, 8).unwrap();
            (slice.as_ptr(), slice.to_vec())
        };
        assert_eq!(&bytes_a, b"RGBA1234");
        let mapped_base = guard.as_ref().expect("slot mapped").ptr as *const u8;
        assert_eq!(ptr_a, mapped_base, "borrow_locked_slot must return direct SHM pointer");

        // Full capacity slice is accepted cleanly.
        let full = ShmRingReader::borrow_locked_slot(&mut guard, &name, SHM_SLOT_BYTES).unwrap();
        assert_eq!(full.len(), SHM_SLOT_BYTES);
        assert_eq!(&full[..8], b"RGBA1234");

        // Bounds checks on MappedSlot::as_slice also reject 0 and > SHM_SLOT_BYTES.
        let slot_ref = guard.as_ref().unwrap();
        assert!(slot_ref.as_slice(0).is_err());
        assert!(slot_ref.as_slice(SHM_SLOT_BYTES + 1).is_err());

        // Owned lock allows zero-copy borrowing inside `spawn_blocking`.
        drop(guard);
        let mut owned_guard = reader.lock_slot_owned(1).await;
        let name_owned = name.clone();
        let sum: u32 = tokio::task::spawn_blocking(move || {
            let slice = ShmRingReader::borrow_locked_slot(&mut owned_guard, &name_owned, 8).unwrap();
            slice.iter().map(|&b| u32::from(b)).sum()
        })
        .await
        .unwrap();
        assert_eq!(sum, b"RGBA1234".iter().map(|&b| u32::from(b)).sum::<u32>());

        unsafe {
            libc::munmap(writer_ptr, SHM_SLOT_BYTES);
        }
    }

    #[tokio::test]
    async fn non_prwk_shm_name_is_rejected_without_unlinking() {
        let reader = ShmRingReader::new();
        let mut guard = reader.lock_slot(0).await;
        for bad in ["/other_shm", "/prwk_", "/prwk_a/b", "/prwk_..foo", "prwk_noslash"] {
            let err = ShmRingReader::borrow_locked_slot(&mut guard, bad, 8)
                .expect_err("non-/prwk_ shm name must be rejected");
            assert!(err.to_string().contains("refusing invalid shm name"), "{err}");
        }
    }

    #[tokio::test]
    async fn short_shm_segment_is_rejected_by_fstat_before_mmap() {
        let name = format!("/prwk_sh_{}", std::process::id());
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
        assert!(writer_fd >= 0);
        assert_eq!(unsafe { libc::ftruncate(writer_fd, 64) }, 0);
        unsafe {
            libc::close(writer_fd);
        }

        let reader = ShmRingReader::new();
        let mut guard = reader.lock_slot(2).await;
        let err = ShmRingReader::borrow_locked_slot(&mut guard, &name, 8)
            .expect_err("short SHM segment must be rejected before mmap");
        assert!(err.to_string().contains("below required"), "{err}");
        assert!(guard.is_none(), "short segment must never be stored as mapped");

        unsafe {
            libc::shm_unlink(cname.as_ptr());
        }
    }

    #[tokio::test]
    async fn retired_slots_are_skipped_by_lock_unretired_slot_owned() {
        let reader = ShmRingReader::new();
        reader.retire_slot(0);
        reader.retire_slot(1);
        reader.retire_slot(2);
        let (idx, guard) = reader
            .lock_unretired_slot_owned()
            .await
            .expect("slot 3 should remain available");
        assert_eq!(idx, 3);
        drop(guard);

        reader.retire_slot(3);
        assert!(
            reader.lock_unretired_slot_owned().await.is_none(),
            "all retired slots must return None"
        );
    }
}
