//! Where a virtual disk keeps its contents.

use nix::fcntl::{FcntlArg, fcntl};
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub trait Disk: Send + Sync {
    /// Size in bytes.
    fn len(&self) -> u64;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn read_at(&self, offset: u64, data: &mut [u8]) -> io::Result<()>;
    fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()>;
    /// Returns once everything written so far is on its way to the disk, and nothing that is written
    /// later can get there before it.
    fn flush(&self) -> io::Result<()>;
}

/// A raw image file.
///
/// On a Mac, waiting until the drive has emptied its own memory takes 4 ms and more, and Windows
/// asks for that again and again, for example when it installs something. So we only wait until the
/// drive has everything and will keep to the order, which is over 20 times as fast. With that, the
/// guest's file system is always in one piece, and a crash of macOS loses nothing. The drive
/// empties its memory soon after, so that a power cut costs no more than the last moment.
pub struct RawDisk {
    file: Arc<File>,
    len: u64,
    settler: Settler,
}

impl RawDisk {
    pub fn new(file: File) -> io::Result<Self> {
        /// How long the drive may keep something in its memory.
        const DELAY: Duration = Duration::from_secs(1);
        let len = file.metadata()?.len();
        let file = Arc::new(file);
        Ok(Self {
            settler: Settler::new(file.clone(), DELAY),
            file,
            len,
        })
    }
}

/// Has the drive empty its memory, a while after it was given something.
struct Settler {
    shared: Arc<Settling>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

struct Settling {
    file: Arc<File>,
    delay: Duration,
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    /// When the drive got the oldest thing that it may still have in its memory.
    since: Option<Instant>,
    /// The drive could not write everything. The guest has to hear about that.
    has_failed: bool,
    stopping: bool,
}

impl Settler {
    fn new(file: Arc<File>, delay: Duration) -> Self {
        Self {
            shared: Arc::new(Settling {
                file,
                delay,
                state: Mutex::default(),
                changed: Condvar::new(),
            }),
            worker: Mutex::default(),
        }
    }

    /// The drive was given something. Fails if there was a problem with what it got before.
    fn note(&self) -> io::Result<()> {
        // Most disks are only read, and need no thread.
        let mut worker = lock(&self.worker);
        if worker.is_none() {
            let shared = self.shared.clone();
            let thread = std::thread::Builder::new().name("disk".into());
            *worker = Some(thread.spawn(move || shared.work())?);
        }
        let mut state = lock(&self.shared.state);
        if std::mem::take(&mut state.has_failed) {
            return Err(io::Error::other("the drive could not write everything"));
        }
        if state.since.is_none() {
            state.since = Some(Instant::now());
            self.shared.changed.notify_one();
        }
        Ok(())
    }
}

impl Drop for Settler {
    fn drop(&mut self) {
        lock(&self.shared.state).stopping = true;
        self.shared.changed.notify_one();
        if let Some(worker) = lock(&self.worker).take() {
            let _ = worker.join();
        }
    }
}

impl Settling {
    fn work(&self) {
        let mut state = lock(&self.state);
        loop {
            let Some(since) = state.since else {
                if state.stopping {
                    return;
                }
                let next = self.changed.wait(state);
                state = next.unwrap_or_else(|poisoned| poisoned.into_inner());
                continue;
            };
            let left = self.delay.saturating_sub(since.elapsed());
            if !left.is_zero() && !state.stopping {
                let next = self.changed.wait_timeout(state, left);
                state = next.unwrap_or_else(|poisoned| poisoned.into_inner()).0;
                continue;
            }
            state.since = None;
            drop(state);
            let result = self.file.sync_data();
            state = lock(&self.state);
            if let Err(error) = result {
                eprintln!("a virtual disk could not be written completely: {error}");
                state.has_failed = true;
            }
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Disk for RawDisk {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_at(&self, offset: u64, data: &mut [u8]) -> io::Result<()> {
        self.file.read_exact_at(data, offset)
    }

    fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        // Writing past the end would grow the file.
        if offset
            .checked_add(data.len() as u64)
            .is_none_or(|end| end > self.len)
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        self.file.write_all_at(data, offset)
    }

    fn flush(&self) -> io::Result<()> {
        match fcntl(&*self.file, FcntlArg::F_BARRIERFSYNC) {
            Ok(_) => self.settler.note(),
            // Not every drive can keep to an order. This one waits until its memory is empty.
            Err(_) => self.file.sync_data(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_drive_gets_to_empty_its_memory() {
        let file = Arc::new(tempfile::tempfile().unwrap());
        let settler = Settler::new(file, Duration::from_millis(50));
        let is_settled = || lock(&settler.shared.state).since.is_none();
        for _ in 0..3 {
            let started = Instant::now();
            settler.note().unwrap();
            settler.note().unwrap();
            assert!(!is_settled() || started.elapsed() >= Duration::from_millis(50));
            while !is_settled() {
                assert!(started.elapsed() < Duration::from_secs(5));
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    #[test]
    fn nothing_waits_when_a_disk_goes_away() {
        let file = tempfile::tempfile().unwrap();
        file.set_len(8192).unwrap();
        let disk = RawDisk::new(file).unwrap();
        disk.write_at(4096, &[7; 4096]).unwrap();
        disk.flush().unwrap();
        let shared = disk.settler.shared.clone();
        let started = Instant::now();
        drop(disk);
        assert!(started.elapsed() < Duration::from_millis(900));
        assert!(lock(&shared.state).since.is_none());
    }

    #[test]
    fn problems_are_not_kept_quiet() {
        let file = Arc::new(tempfile::tempfile().unwrap());
        let settler = Settler::new(file, Duration::from_secs(1));
        lock(&settler.shared.state).has_failed = true;
        assert!(settler.note().is_err());
        assert!(settler.note().is_ok());
    }
}
