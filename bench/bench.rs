//! Measures processors, memory and a disk. The same program runs on the Mac and in a guest.
//!
//!     bench THREADS FILE_OR_DISK MIB
//!
//! Prints one `name value unit` per line. Overwrites the file or disk.

use std::fs::{File, OpenOptions};
use std::hint::black_box;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::time::{Duration, Instant};

const MIB: usize = 1 << 20;
const PAGE: usize = 4096;
const ROUNDS: usize = 3;

/// Multiplies two matrices, which keeps one core busy with numbers and its caches.
fn multiply(size: usize) -> f64 {
    let a: Vec<f64> = (0..size * size).map(|i| (i % 97) as f64 * 0.5).collect();
    let b: Vec<f64> = (0..size * size).map(|i| (i % 89) as f64 * 0.25).collect();
    let mut c = vec![0.0; size * size];
    for row in 0..size {
        for middle in 0..size {
            let factor = a[row * size + middle];
            let from = &b[middle * size..][..size];
            for (sum, value) in c[row * size..][..size].iter_mut().zip(from) {
                *sum += factor * value;
            }
        }
    }
    black_box(c)[size + 1]
}

/// Whole numbers and branches: how many numbers below `end` are prime.
fn primes(end: u64) -> usize {
    let is_prime = |n: &u64| (2..).take_while(|d| d * d <= *n).all(|d| n % d != 0);
    (2..end).filter(is_prime).count()
}

fn work() {
    black_box(multiply(black_box(400)));
    black_box(primes(black_box(300_000)));
}

/// Units of work a second with this many threads.
fn processors(threads: usize) -> f64 {
    const EACH: usize = 12;
    let start = Instant::now();
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| (0..EACH).for_each(|_| work()));
        }
    });
    (threads * EACH) as f64 / start.elapsed().as_secs_f64()
}

/// GB/s when copying what no cache can hold.
fn memory() -> f64 {
    let from = vec![1_u8; 512 * MIB];
    let mut to = vec![2_u8; 512 * MIB];
    let start = Instant::now();
    for _ in 0..4 {
        to.copy_from_slice(black_box(&from));
        black_box(&mut to);
    }
    (4 * from.len()) as f64 / start.elapsed().as_secs_f64() / 1e9
}

unsafe extern "C" {
    fn fcntl(file: i32, command: i32, ...) -> i32;
}

/// Without the system's own cache.
fn open(path: &str) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(cfg!(target_os = "macos"));
    #[cfg(target_os = "linux")]
    options.custom_flags(0x10000); // O_DIRECT on arm64
    #[cfg(target_os = "macos")]
    options.custom_flags(0);
    let file = options.open(path)?;
    #[cfg(target_os = "macos")]
    // SAFETY: F_NOCACHE takes a number and changes only this file.
    unsafe {
        fcntl(file.as_raw_fd(), 48, 1)
    };
    #[cfg(target_os = "linux")]
    let _ = (file.as_raw_fd(), fcntl as unsafe extern "C" fn(i32, i32, ...) -> i32);
    Ok(file)
}

/// Memory at the start of a page, which `O_DIRECT` needs.
fn aligned(memory: &mut [u8], length: usize) -> &mut [u8] {
    let skip = memory.as_ptr().align_offset(PAGE);
    &mut memory[skip..][..length]
}

/// GB/s one after the other, and 4 KiB reads a second in no order.
fn disk(path: &str, mib: usize) -> io::Result<(f64, f64, f64)> {
    let file = open(path)?;
    let mut memory = vec![0; MIB + PAGE];
    let block = aligned(&mut memory, MIB);
    let mut random = 0x9E37_79B9_7F4A_7C15_u64;
    let mut next = || {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        random
    };
    for bytes in block.chunks_exact_mut(8) {
        bytes.copy_from_slice(&next().to_le_bytes());
    }
    let start = Instant::now();
    for at in 0..mib {
        block[0] = at as u8;
        file.write_all_at(block, (at * MIB) as u64)?;
    }
    let write = (mib * MIB) as f64 / start.elapsed().as_secs_f64() / 1e9;
    let start = Instant::now();
    for at in 0..mib {
        file.read_exact_at(block, (at * MIB) as u64)?;
    }
    let read = (mib * MIB) as f64 / start.elapsed().as_secs_f64() / 1e9;
    let (start, mut count) = (Instant::now(), 0_u64);
    while start.elapsed() < Duration::from_secs(1) {
        let page = next() % (mib * MIB / PAGE) as u64;
        file.read_exact_at(&mut block[..PAGE], page * PAGE as u64)?;
        count += 1;
    }
    Ok((write, read, count as f64 / start.elapsed().as_secs_f64()))
}

/// The middle one of several rounds.
fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    values[values.len() / 2]
}

fn main() -> io::Result<()> {
    let arguments: Vec<String> = std::env::args().collect();
    let [_, threads, path, mib] = arguments.as_slice() else {
        return Err(io::Error::other("bench THREADS FILE_OR_DISK MIB"));
    };
    let threads = threads.parse().map_err(io::Error::other)?;
    let mib = mib.parse().map_err(io::Error::other)?;
    let rounds = |measure: &dyn Fn() -> f64| median((0..ROUNDS).map(|_| measure()).collect());
    work();
    println!("one-core {:.2} units/s", rounds(&|| processors(1)));
    println!("all-cores {:.2} units/s", rounds(&|| processors(threads)));
    println!("memory-copy {:.2} GB/s", rounds(&memory));
    let disks: Vec<_> = (0..ROUNDS).map(|_| disk(path, mib)).collect::<io::Result<_>>()?;
    println!("disk-write {:.2} GB/s", median(disks.iter().map(|d| d.0).collect()));
    println!("disk-read {:.2} GB/s", median(disks.iter().map(|d| d.1).collect()));
    println!("disk-random-read {:.0} IOPS", median(disks.iter().map(|d| d.2).collect()));
    Ok(())
}
