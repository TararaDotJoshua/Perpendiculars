//! Plays what a guest plays, on whichever output the person has chosen for the Mac.

#![allow(unsafe_code)]

mod ffi;
mod ring;

use perp_devices::hda::{Frame, Speakers};
use ring::{Pace, Ring};
use std::ffi::c_void;
use std::fmt;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::ptr::null_mut;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

/// Starting the output takes long, so it goes on for a while after the last sound.
const REST: Duration = Duration::from_secs(5);
/// How long to wait before trying again when there is no output.
const RETRY: Duration = Duration::from_secs(2);

/// The Mac's sound output. It is only in use while there is something to play.
pub struct MacSpeakers {
    ring: Arc<Ring>,
    state: Mutex<State>,
}

struct State {
    /// The rate and the pace of what plays now.
    playing: Option<(u32, Pace)>,
    last_rate: u32,
    orders: Sender<Order>,
    recording: Option<Sender<Vec<Frame>>>,
    is_muted: bool,
}

/// What the thread that owns the output should do. Starting and stopping may take long.
enum Order {
    Play(u32),
    Rest,
}

impl MacSpeakers {
    pub fn new() -> io::Result<Self> {
        let ring = Arc::new(Ring::default());
        let (orders, receiver) = mpsc::channel();
        std::thread::Builder::new()
            .name("sound output".into())
            .spawn({
                let ring = ring.clone();
                move || run(&ring, &receiver)
            })?;
        Ok(Self {
            ring,
            state: Mutex::new(State {
                playing: None,
                last_rate: 0,
                orders,
                recording: None,
                is_muted: false,
            }),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Plays silence instead of what the guest plays, which notices nothing.
    pub fn set_muted(&self, is_muted: bool) {
        self.lock().is_muted = is_muted;
    }

    /// Also writes everything that the guest plays into `file`, as pairs of 32-bit floating-point
    /// numbers.
    pub fn record(&self, file: Option<File>) {
        // On a thread of its own, because the disk may take its time, and the guest would wait.
        let recording = file.and_then(|file| {
            let (send, frames) = mpsc::channel();
            let writer = std::thread::Builder::new().name("recording".into());
            let result = writer.spawn(move || {
                if let Err(error) = write(file, &frames) {
                    eprintln!("cannot record: {error}");
                }
            });
            result.is_ok().then_some(send)
        });
        self.lock().recording = recording;
    }

    /// How it is going, for people who look for errors.
    pub fn report(&self) -> String {
        let state = self.lock();
        let gaps = self.ring.gaps();
        match &state.playing {
            Some((rate, pace)) => format!(
                "sound: {rate} Hz, {gaps} gaps, {:.0} ms kept, speed {:.5}",
                pace.margin() * 1000.0,
                pace.speed
            ),
            None => format!("sound: nothing plays, {gaps} gaps"),
        }
    }
}

impl Speakers for MacSpeakers {
    fn prepare(&self) {
        if let Err(error) = be_punctual() {
            eprintln!("sound may stutter when the Mac is busy: {error}");
        }
    }

    fn play(&self, rate: u32, frames: &[Frame]) -> f64 {
        let mut state = self.lock();
        let state = &mut *state;
        if let Some(recording) = &state.recording
            && recording.send(frames.to_vec()).is_err()
        {
            state.recording = None;
        }
        if state.playing.as_ref().is_none_or(|(old, _)| *old != rate) {
            if state.last_rate != rate {
                state.last_rate = rate;
                self.ring.clear();
            }
            self.ring.begin();
            state.playing = Some((rate, Pace::new(rate, &self.ring)));
            let _ = state.orders.send(Order::Play(rate));
        }
        if state.is_muted {
            self.ring.push(&vec![Frame::default(); frames.len()]);
        } else {
            self.ring.push(frames);
        }
        state
            .playing
            .as_mut()
            .map_or(1.0, |(_, pace)| pace.next(&self.ring, frames.len()))
    }

    fn stop(&self) {
        let mut state = self.lock();
        if state.playing.take().is_some() {
            self.ring.end();
            let _ = state.orders.send(Order::Rest);
        }
    }
}

/// Writes to the file until nothing more comes.
fn write(file: File, frames: &Receiver<Vec<Frame>>) -> io::Result<()> {
    let mut file = BufWriter::new(file);
    for frames in frames {
        let numbers = frames.iter().flatten().flat_map(|n| n.to_le_bytes());
        file.write_all(&numbers.collect::<Vec<u8>>())?;
    }
    file.flush()
}

/// Turns the output on and off until nobody can order anything any more.
fn run(ring: &Arc<Ring>, orders: &Receiver<Order>) {
    let mut output: Option<Output> = None;
    let mut wanted = None;
    let mut has_failed = false;
    loop {
        let order = match (wanted, &output) {
            (None, Some(_)) => orders.recv_timeout(REST),
            (Some(_), None) => orders.recv_timeout(RETRY),
            _ => orders.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match order {
            Ok(Order::Play(rate)) => wanted = Some(rate),
            Ok(Order::Rest) => {
                wanted = None;
                continue;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        let Some(rate) = wanted else {
            output = None;
            continue;
        };
        if output.as_ref().is_some_and(|output| output.rate == rate) {
            continue;
        }
        // Ends the old one first.
        drop(output.take());
        match Output::start(ring.clone(), rate) {
            Ok(new) => {
                output = Some(new);
                has_failed = false;
            }
            Err(error) => {
                if !has_failed {
                    eprintln!("cannot play sound: {error}");
                }
                has_failed = true;
            }
        }
    }
}

/// What Core Audio calls the default output unit. It moves along when the person chooses another
/// output, and converts to whatever that one needs.
struct Output {
    unit: ffi::Unit,
    rate: u32,
    /// The callback reads from here.
    _ring: Arc<Ring>,
}

#[derive(Debug)]
struct Failure {
    what: &'static str,
    status: ffi::Status,
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} failed with error {}", self.what, self.status)
    }
}

fn check(what: &'static str, status: ffi::Status) -> Result<(), Failure> {
    if status == 0 {
        Ok(())
    } else {
        Err(Failure { what, status })
    }
}

impl Output {
    fn start(ring: Arc<Ring>, rate: u32) -> Result<Self, Failure> {
        static DEFAULT: ffi::Description = ffi::DEFAULT_OUTPUT;
        let mut unit = null_mut();
        // SAFETY: the description lives forever.
        let wanted = &raw const DEFAULT;
        let component = unsafe { ffi::AudioComponentFindNext(null_mut(), wanted) };
        if component.is_null() {
            return Err(Failure {
                what: "finding the output",
                status: -1,
            });
        }
        // SAFETY: the component was just found, and `unit` is a place for one pointer.
        let status = unsafe { ffi::AudioComponentInstanceNew(component, &raw mut unit) };
        check("opening the output", status)?;
        // From here on, dropping it cleans up.
        let output = Self {
            unit,
            rate,
            _ring: ring.clone(),
        };
        const NUMBER: u32 = size_of::<f32>() as u32;
        let format = ffi::Format {
            rate: rate.into(),
            id: ffi::FORMAT_PLAIN,
            flags: ffi::FORMAT_FLOAT_PACKED,
            packet_size: 2 * NUMBER,
            packet_frames: 1,
            frame_size: 2 * NUMBER,
            channels: 2,
            bits: 8 * NUMBER,
            reserved: 0,
        };
        output.set("choosing the format", ffi::PROPERTY_FORMAT, &format)?;
        let callback = ffi::CallbackAndContext {
            callback: fill,
            context: Arc::as_ptr(&ring).cast_mut().cast(),
        };
        output.set("connecting the output", ffi::PROPERTY_CALLBACK, &callback)?;
        // SAFETY: the unit is open, and has everything that it needs.
        check("preparing the output", unsafe {
            ffi::AudioUnitInitialize(unit)
        })?;
        // SAFETY: the same. The ring lives as long as `output`, whose end stops the callback.
        check("starting the output", unsafe {
            ffi::AudioOutputUnitStart(unit)
        })?;
        Ok(output)
    }

    fn set<T>(&self, what: &'static str, property: u32, value: &T) -> Result<(), Failure> {
        let size = size_of::<T>() as u32;
        // SAFETY: Core Audio copies `size` bytes. Each property is used with its own type.
        check(what, unsafe {
            ffi::AudioUnitSetProperty(
                self.unit,
                property,
                ffi::SCOPE_INPUT,
                0,
                (&raw const *value).cast(),
                size,
            )
        })
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        // SAFETY: the unit is open, and nobody uses it afterwards. Stopping waits for the callback.
        // There is nothing to do about errors.
        unsafe {
            ffi::AudioOutputUnitStop(self.unit);
            ffi::AudioUnitUninitialize(self.unit);
            ffi::AudioComponentInstanceDispose(self.unit);
        }
    }
}

/// Core Audio calls this on its own thread whenever the output needs more.
///
/// # Safety
///
/// `context` must point to a [`Ring`], and `data` must be nothing or a list of buffers.
unsafe extern "C" fn fill(
    context: *mut c_void,
    flags: *mut u32,
    _time: *const c_void,
    _bus: u32,
    frames: u32,
    data: *mut ffi::BufferList,
) -> ffi::Status {
    const SILENCE: u32 = 1 << 4;
    // SAFETY: as the caller promises.
    let (ring, list) = unsafe { (&*context.cast::<Ring>(), data.as_mut()) };
    let Some(list) = list.filter(|list| list.count > 0 && !list.first.data.is_null()) else {
        return 0;
    };
    let count = (list.first.size as usize / size_of::<f32>()).min(2 * frames as usize);
    // SAFETY: Core Audio says that the buffer has that size, and nobody else uses it during the
    // call. Its alignment is far more than that of a number, and it was initialized.
    let out = unsafe { std::slice::from_raw_parts_mut(list.first.data.cast::<f32>(), count) };
    if !ring.take(out) {
        // SAFETY: Core Audio provides a place for the flags.
        if let Some(flags) = unsafe { flags.as_mut() } {
            *flags |= SILENCE;
        }
    }
    0
}

/// Has macOS wake this thread at the right moment, however busy the Mac is.
fn be_punctual() -> io::Result<()> {
    let mut base = ffi::Timebase::default();
    // SAFETY: writes to `base`, which has the right type.
    let status = unsafe { ffi::mach_timebase_info(&raw mut base) };
    if status != 0 || base.nanoseconds == 0 {
        return Err(io::Error::other("the Mac has no clock"));
    }
    let ticks = |time: Duration| {
        let nanoseconds = time.as_nanos() as u64;
        (nanoseconds * u64::from(base.ticks) / u64::from(base.nanoseconds)) as u32
    };
    let mut policy = libc::thread_time_constraint_policy {
        period: ticks(Duration::from_millis(2)),
        computation: ticks(Duration::from_micros(200)),
        constraint: ticks(Duration::from_millis(1)),
        preemptible: 1,
    };
    // SAFETY: changes how the calling thread is scheduled. The policy has the type and the size
    // that go with its name.
    let status = unsafe {
        libc::thread_policy_set(
            libc::pthread_mach_thread_np(libc::pthread_self()),
            libc::THREAD_TIME_CONSTRAINT_POLICY as u32,
            (&raw mut policy).cast(),
            libc::THREAD_TIME_CONSTRAINT_POLICY_COUNT,
        )
    };
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::other(format!("error {status}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_punctual_thread_can_be_had() {
        std::thread::spawn(|| be_punctual().unwrap())
            .join()
            .unwrap();
    }

    /// Uses the real output, but without a sound. A Mac without any is fine too.
    #[test]
    fn silence_reaches_the_output() {
        let speakers = MacSpeakers::new().unwrap();
        let start = std::time::Instant::now();
        let mut sent = 0;
        let mut speed = 1.0;
        while start.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(2));
            let due = (start.elapsed().as_secs_f64() * 48_000.0) as usize;
            speed = speakers.play(48_000, &vec![[0.0; 2]; due - sent]);
            sent = due;
        }
        println!("{}", speakers.report());
        assert!((speed - 1.0).abs() < 0.011);
        speakers.stop();
        assert!(speakers.report().contains("nothing"));
    }
}
