//! Memory that the render server shares with us as a file.

use perp_devices::gpu::Refused;
use perp_hv::HostMemory;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::ptr::null_mut;
use vm_memory::VolatileSlice;

pub struct View {
    address: *mut libc::c_void,
    /// As long as the file.
    whole: usize,
    /// How much of it to show to a guest.
    shown: usize,
}

// SAFETY: it is only a piece of memory, which may be unmapped from any thread. All access goes
// through volatile copies, which expect others to change it.
unsafe impl Send for View {}
// SAFETY: as above.
unsafe impl Sync for View {}

impl View {
    /// # Safety
    ///
    /// `file` is an open file that nobody else is going to close, or not a file at all.
    pub unsafe fn new(file: RawFd) -> io::Result<Self> {
        if file < 0 {
            return Err(io::ErrorKind::NotFound.into());
        }
        // SAFETY: as the caller promises.
        let file = unsafe { File::from_raw_fd(file) };
        // Touching anything beyond the end of the file would kill the process.
        let len = file.metadata()?.len();
        let len = usize::try_from(len).map_err(io::Error::other)?;
        // SAFETY: maps to a new place, chosen by the system.
        let address = unsafe {
            let access = libc::PROT_READ | libc::PROT_WRITE;
            libc::mmap(
                null_mut(),
                len,
                access,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if address == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            address,
            whole: len,
            shown: len,
        })
    }

    /// Shows only the first `size` bytes. Fails if there are not that many.
    pub fn shorten(mut self, size: u64) -> Result<Self, Refused> {
        let size = usize::try_from(size).map_err(|_| Refused)?;
        if size > self.whole {
            return Err(Refused);
        }
        self.shown = size;
        Ok(self)
    }

    pub fn start(&self) -> *mut u8 {
        self.address.cast()
    }

    /// How many bytes there are, no matter how many are shown.
    pub fn whole(&self) -> usize {
        self.whole
    }

    pub fn read(&self, offset: u64, data: &mut [u8]) -> Result<(), Refused> {
        let offset = usize::try_from(offset).map_err(|_| Refused)?;
        // SAFETY: the memory stays mapped as long as `self`, and is `whole` bytes long. The other
        // process cannot make the file shorter, because macOS only lets shared memory be sized once.
        let all = unsafe { VolatileSlice::new(self.address.cast(), self.whole) };
        let part = all.subslice(offset, data.len()).map_err(|_| Refused)?;
        part.copy_to(data);
        Ok(())
    }
}

impl Drop for View {
    fn drop(&mut self) {
        // SAFETY: mapped by `new`, and nothing uses it any more.
        unsafe { libc::munmap(self.address, self.whole) };
    }
}

// SAFETY: the memory stays in place, readable and writable, until `self` is dropped.
unsafe impl HostMemory for View {
    fn address(&self) -> *mut u8 {
        self.address.cast()
    }

    fn len(&self) -> usize {
        self.shown
    }
}
