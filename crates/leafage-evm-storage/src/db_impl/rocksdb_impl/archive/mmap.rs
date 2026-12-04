//! Read-only file mappings (`mmap`) for archive index tables whose size grows
//! with the chain's block height.
//!
//! Keeping these tables in the kernel's page cache instead of anonymous `Vec`
//! allocations lets nodes with ample RAM keep hot pages resident with zero I/O,
//! while memory-constrained containers evict cold historical pages
//! automatically instead of growing irreclaimable RSS linearly with height.

use std::fs::File;
use std::io;
use std::os::unix::io::AsRawFd;
use std::ptr::NonNull;

/// A read-only memory mapping of `[0, len)` of a file.
pub(crate) struct Mmap {
    ptr: NonNull<u8>,
    len: usize,
}

// SAFETY: the mapping is strictly `PROT_READ`, valid for `len` bytes until
// `Drop` unmaps it, and no mutable alias to the mapped region exists in safe
// Rust.
unsafe impl Send for Mmap {}
unsafe impl Sync for Mmap {}

impl Mmap {
    /// An empty mapping that owns no kernel virtual range and never calls
    /// `munmap`.
    pub(crate) const fn empty() -> Self {
        Self {
            ptr: NonNull::dangling(),
            len: 0,
        }
    }

    /// Map the first `len` bytes of `file` read-only (`PROT_READ | MAP_SHARED`).
    ///
    /// Returns `UnexpectedEof` if `file` is shorter than `len` so callers never
    /// establish a mapping extending beyond EOF (avoiding `SIGBUS` on read).
    /// When `random` is true, advises the kernel (`MADV_RANDOM`) to fault
    /// individual pages instead of reading ahead unrelated neighbours.
    pub(crate) fn open_file(file: &File, len: usize, random: bool) -> io::Result<Self> {
        if len == 0 {
            return Ok(Self::empty());
        }
        let file_len = file.metadata()?.len();
        if (len as u64) > file_len {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("cannot mmap {len} bytes of a {file_len}-byte file"),
            ));
        }
        // SAFETY: `len > 0`, `file` is a valid open file descriptor with read
        // permission, and the kernel chooses a fresh virtual address range.
        let raw = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if raw == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        if random {
            // Advice only; ignore failure on filesystems/kernels that reject it.
            unsafe {
                let _ = libc::madvise(raw, len, libc::MADV_RANDOM);
            }
        }
        let ptr = NonNull::new(raw.cast::<u8>()).expect("mmap returned null without MAP_FAILED");
        Ok(Self { ptr, len })
    }

    #[inline]
    pub(crate) fn as_slice(&self) -> &[u8] {
        // SAFETY: for `len == 0`, `NonNull::dangling()` satisfies `from_raw_parts`;
        // for `len > 0`, `[ptr, ptr + len)` is a live `PROT_READ` mapping within
        // the file's validated length.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
}

impl Drop for Mmap {
    fn drop(&mut self) {
        if self.len > 0 {
            // SAFETY: `ptr` and `len` came from a successful `libc::mmap`.
            unsafe {
                let _ = libc::munmap(self.ptr.as_ptr().cast(), self.len);
            }
        }
    }
}

/// Advise the kernel on Linux that sequential buffered I/O on `file` will not
/// be reused soon, keeping one-off CRC scans or index writes from evicting hot
/// archive pages out of a memory-limited container's page cache.
#[cfg(target_os = "linux")]
pub(crate) fn fadvise_dontneed(file: &File) {
    unsafe {
        let _ = libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED);
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn fadvise_dontneed(_file: &File) {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn empty_and_populated_mappings_and_unlink_survival() {
        let dir = std::env::temp_dir().join(format!("leafage-mmap-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("data.bin");

        let empty_file = File::create(&path).unwrap();
        drop(empty_file);
        let f = File::open(&path).unwrap();
        let empty = Mmap::open_file(&f, 0, false).unwrap();
        assert!(empty.as_slice().is_empty());
        assert_eq!(
            Mmap::open_file(&f, 1, false).err().unwrap().kind(),
            io::ErrorKind::UnexpectedEof
        );
        drop(empty);
        drop(f);

        let payload: Vec<u8> = (0..10_000usize).map(|i| (i * 31 + 7) as u8).collect();
        {
            let mut out = File::create(&path).unwrap();
            out.write_all(&payload).unwrap();
            out.sync_all().unwrap();
        }
        let f = File::open(&path).unwrap();
        let map = Mmap::open_file(&f, payload.len(), true).unwrap();
        // Closing the file descriptor and unlinking the path must keep the
        // existing mapping readable until `map` is dropped.
        drop(f);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(map.as_slice(), payload.as_slice());
        drop(map);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
