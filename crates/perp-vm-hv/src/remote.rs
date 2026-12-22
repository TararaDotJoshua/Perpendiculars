//! A socket for scripts: take pictures of the screen, and use the keyboard and the pointer.
//!
//! Each line is a command, and gets one line back: `ok`, or what went wrong.

use crate::front::{Front, Pointer};
use crate::window::WindowControl;
use perp_agent_host::Watcher;
use perp_devices::gpu::{Look, Mode};
use perp_devices::ramfb::Picture;
use perp_hv::{Haste, Thread};
use std::error::Error;
use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// Long enough for the guest to see a key go down, and short enough to type fast.
const KEY_TIME: Duration = Duration::from_millis(12);

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// The window, once there is one.
type Control = Arc<OnceLock<WindowControl>>;

pub fn serve(listener: UnixListener, front: Arc<Front>, window: Control) {
    for stream in listener.incoming().map_while(io::Result::ok) {
        // A client that leaves is no reason to stop.
        let _ = serve_one(&stream, &front, &window);
        front.release_all_keys();
    }
}

fn serve_one(stream: &UnixStream, front: &Front, window: &Control) -> io::Result<()> {
    for line in BufReader::new(stream).lines() {
        let answer = match run(&line?, front, window) {
            Ok(()) => "ok".into(),
            Err(error) => error.to_string().replace('\n', " "),
        };
        writeln!(&*stream, "{answer}")?;
    }
    Ok(())
}

fn run(line: &str, front: &Front, window: &Control) -> Result<()> {
    let (command, rest) = line.split_once(' ').unwrap_or((line, ""));
    match command {
        "screenshot" => screenshot(front, rest),
        // Keys that are held together, such as `key alt+f4`.
        "key" => {
            let keys: Vec<u8> = rest.split('+').map(named_key).collect::<Result<_>>()?;
            press(front, &keys);
            Ok(())
        }
        // The same as above, but as keys of the Mac: `mac-key windows+c` is Command-C.
        "mac-key" => {
            let window = window.get().ok_or("there are no windows here")?;
            let keys: Vec<u8> = rest.split('+').map(named_key).collect::<Result<_>>()?;
            for (pressed, keys) in [
                (true, keys.clone()),
                (false, keys.into_iter().rev().collect()),
            ] {
                keys.into_iter().for_each(|key| window.key(key, pressed));
                std::thread::sleep(KEY_TIME);
            }
            Ok(())
        }
        "type" => {
            for character in rest.chars() {
                let (shift, usage) =
                    key_for(character).ok_or_else(|| format!("cannot type {character:?}"))?;
                let keys = [SHIFT, usage];
                press(front, if shift { &keys } else { &keys[1..] });
            }
            Ok(())
        }
        "move" | "click" | "double-click" | "right-click" => {
            let (buttons, times) = match command {
                "move" => (0, 0),
                "right-click" => (2, 1),
                "double-click" => (1, 2),
                _ => (1, 1),
            };
            point(front, rest, buttons, times)
        }
        // `drag X Y X Y`: takes hold of something, and lets go of it half a second later.
        "drag" => {
            let numbers: Vec<f64> = rest
                .split(' ')
                .map(str::parse)
                .collect::<std::result::Result<_, _>>()?;
            let &[left, top, right, bottom] = &numbers[..] else {
                return Err("expected four numbers".into());
            };
            drag(front, window, (left, top), (right, bottom))
        }
        // Draws what the Mac should show as the pointer into a file.
        "pointer" => {
            let host = front.agent().ok_or("this machine has no agent")?;
            let shape = host.pointer().ok_or("there is nothing to draw")?;
            let pixels = shape.pixels().ok_or("the agent sends nonsense")?;
            println!("pointer {}x{}, {:?}", shape.width, shape.height, shape.hot);
            let file = BufWriter::new(File::create(rest)?);
            let mut encoder = png::Encoder::new(file, shape.width, shape.height);
            encoder.set_color(png::ColorType::Rgba);
            let bytes: Vec<u8> = pixels
                .iter()
                .flat_map(|pixel| pixel.rotate_left(8).to_be_bytes())
                .collect();
            encoder.write_header()?.write_image_data(&bytes)?;
            Ok(())
        }
        "resize" => {
            // The density is 1 if it is left out.
            let mut numbers = rest.split(' ');
            let mut side = || numbers.next().ok_or("expected two numbers");
            let mut mode = Mode::plain(side()?.parse()?, side()?.parse()?);
            if let Some(density) = numbers.next() {
                mode.density = density.parse()?;
            }
            front.resize(mode);
            Ok(())
        }
        "patience" => {
            front.set_patience(rest.parse()?);
            Ok(())
        }
        // As if the window were the one that the user works in.
        "focus" => {
            front.set_focus(rest != "off");
            Ok(())
        }
        // Prints the guest's windows whenever one changes.
        "windows" => {
            let host = front.agent().ok_or("this machine has no agent")?;
            let print: Watcher = Arc::new(|windows| {
                let Some(windows) = windows else {
                    return println!("the windows cannot be seen");
                };
                let list: Vec<_> = windows.iter().map(|window| format!("  {window}")).collect();
                println!("{} windows\n{}", list.len(), list.join("\n"));
            });
            // Whoever shows them among the Mac's must keep hearing of them.
            if let Some(windows) = host.windows().filter(|_| rest != "off") {
                print(Some(&windows));
                return Ok(());
            }
            host.watch_windows((rest != "off").then_some(print), None);
            Ok(())
        }
        // Shows them among the Mac's.
        "apart" => {
            let window = window.get().ok_or("there are no windows here")?;
            window.set_apart(rest != "off");
            Ok(())
        }
        // `window ID ORDER`, such as `window 7 close`.
        "window" => {
            let host = front.agent().ok_or("this machine has no agent")?;
            let (id, order) = rest
                .split_once(' ')
                .ok_or("expected a window and an order")?;
            if !host.order_window(id.parse()?, order.parse()?) {
                return Err("no agent is connected".into());
            }
            Ok(())
        }
        "report" => {
            front.report();
            Ok(())
        }
        // Prints how long it takes until the guest's picture changes after a key. `reaction a 0 0 64
        // 32` only looks at that part, if something else moves on the screen.
        "reaction" => {
            let (key, part) = rest.split_once(' ').unwrap_or((rest, ""));
            let key = named_key(key)?;
            let part: std::result::Result<Vec<usize>, _> =
                part.split_whitespace().map(str::parse).collect();
            let part = part?;
            let mut times = Vec::new();
            for _ in 0..20 {
                times.extend(reaction(front, key, part.as_slice().try_into().ok()));
                std::thread::sleep(Duration::from_millis(230));
            }
            times.sort();
            let at = |part: usize| times.get(times.len() * part / 10).copied();
            println!(
                "{} of 20 keys changed something: 10 % after {:.1?}, half after {:.1?}, 90 % after {:.1?}",
                times.len(),
                at(1).unwrap_or_default(),
                at(5).unwrap_or_default(),
                at(9).unwrap_or_default(),
            );
            Ok(())
        }
        // Until it is called without a name.
        "record" => {
            let file = (!rest.is_empty()).then(|| File::create(rest));
            front.record(file.transpose()?);
            Ok(())
        }
        "pause" => {
            front.pause();
            Ok(())
        }
        "resume" => {
            front.resume();
            Ok(())
        }
        "power-button" => {
            front.press_power_button();
            Ok(())
        }
        "reset" => {
            front.reset();
            Ok(())
        }
        "off" => {
            front.turn_off();
            Ok(())
        }
        _ => Err(format!("unknown command {command:?}").into()),
    }
}

fn screenshot(front: &Front, path: &str) -> Result<()> {
    let mut picture = Picture::default();
    if !front.copy_picture(&mut picture) {
        return Err("the guest shows nothing yet".into());
    }
    let file = BufWriter::new(File::create(path)?);
    let mut encoder = png::Encoder::new(file, picture.width, picture.height);
    encoder.set_color(png::ColorType::Rgb);
    let pixels = picture.pixels.iter();
    let bytes: Vec<u8> = pixels
        .flat_map(|pixel| {
            let [blue, green, red, _] = pixel.to_le_bytes();
            [red, green, blue]
        })
        .collect();
    encoder.write_header()?.write_image_data(&bytes)?;
    Ok(())
}

fn press(front: &Front, keys: &[u8]) {
    keys.iter().for_each(|&key| front.key(key, true));
    std::thread::sleep(KEY_TIME);
    keys.iter().rev().for_each(|&key| front.key(key, false));
    std::thread::sleep(KEY_TIME);
}

fn reaction(front: &Front, key: u8, part: Option<[usize; 4]>) -> Option<Duration> {
    const LONGEST: Duration = Duration::from_millis(400);
    let mut picture = Picture::default();
    let mut seen = || -> Vec<u32> {
        let Some([left, top, width, height]) = part else {
            return Vec::new();
        };
        front.copy_picture(&mut picture);
        let rows = picture.pixels.chunks(picture.width.max(1) as usize);
        let rows = rows.skip(top).take(height);
        rows.flat_map(|row| row.iter().skip(left).take(width).copied())
            .collect()
    };
    let old = seen();
    let mut look = Look::default();
    front.look(&mut look);
    let mut before = look.picture_version;
    let start = Instant::now();
    front.key(key, true);
    let mut time = None;
    while time.is_none() && start.elapsed() < LONGEST {
        std::thread::sleep(Duration::from_micros(200));
        front.look(&mut look);
        if look.picture_version != before {
            before = look.picture_version;
            let now = start.elapsed();
            if part.is_none() || seen() != old {
                time = Some(now);
            }
        }
    }
    front.key(key, false);
    time
}

/// `at` is `x y`, in the pixels of a screenshot.
fn point(front: &Front, at: &str, buttons: u8, times: u32) -> Result<()> {
    let mut picture = Picture::default();
    if !front.copy_picture(&mut picture) {
        return Err("the guest shows nothing yet".into());
    }
    let (x, y) = at.split_once(' ').ok_or("expected two numbers")?;
    let up = Pointer {
        x: x.parse()?,
        y: y.parse()?,
        width: picture.width.into(),
        height: picture.height.into(),
        ..Pointer::default()
    };
    front.pointer(up);
    std::thread::sleep(KEY_TIME * 2);
    for _ in 0..times {
        front.pointer(Pointer { buttons, ..up });
        std::thread::sleep(KEY_TIME * 2);
        front.pointer(up);
        std::thread::sleep(KEY_TIME * 2);
    }
    Ok(())
}

fn drag(front: &Front, window: &Control, from: (f64, f64), to: (f64, f64)) -> Result<()> {
    const STEPS: u32 = 60;
    // As often as a good mouse says something.
    const PACE: Duration = Duration::from_micros(8333);
    let mut picture = Picture::default();
    if !front.copy_picture(&mut picture) {
        return Err("the guest shows nothing yet".into());
    }
    let at = |step: u32, buttons| {
        let part = f64::from(step) / f64::from(STEPS);
        let pointer = Pointer {
            x: from.0 + (to.0 - from.0) * part,
            y: from.1 + (to.1 - from.1) * part,
            width: picture.width.into(),
            height: picture.height.into(),
            buttons,
            ..Pointer::default()
        };
        // The same way as from the hand, because windows of the Mac follow it by themselves.
        match window.get() {
            Some(window) => window.pointer(pointer),
            None => front.pointer(pointer),
        }
    };
    let thread = Thread::current();
    // Otherwise macOS would wake it too late for this pace.
    thread.set_haste(Haste::Hurried);
    at(0, 0);
    std::thread::sleep(KEY_TIME * 2);
    let start = Instant::now();
    for step in 0..=STEPS {
        std::thread::sleep((PACE * step).saturating_sub(start.elapsed()));
        at(step, 1);
    }
    std::thread::sleep(PACE);
    at(STEPS, 0);
    thread.set_haste(Haste::Usual);
    Ok(())
}

const SHIFT: u8 = 0xe1;

fn named_key(name: &str) -> Result<u8> {
    let function = name
        .strip_prefix('f')
        .and_then(|number| number.parse::<u8>().ok());
    if let Some(number @ 1..=12) = function {
        return Ok(0x3a + number - 1);
    }
    let mut characters = name.chars();
    if let (Some(character), None) = (characters.next(), characters.next())
        && let Some((false, usage)) = key_for(character)
    {
        return Ok(usage);
    }
    Ok(match name {
        "enter" => 0x28,
        "escape" => 0x29,
        "backspace" => 0x2a,
        "tab" => 0x2b,
        "space" => 0x2c,
        "print-screen" => 0x46,
        "home" => 0x4a,
        "page-up" => 0x4b,
        "delete" => 0x4c,
        "end" => 0x4d,
        "page-down" => 0x4e,
        "right" => 0x4f,
        "left" => 0x50,
        "down" => 0x51,
        "up" => 0x52,
        "control" => 0xe0,
        "shift" => SHIFT,
        "alt" => 0xe2,
        "windows" => 0xe3,
        _ => return Err(format!("unknown key {name:?}").into()),
    })
}

/// The key for a character on a US keyboard, and whether it needs shift.
fn key_for(character: char) -> Option<(bool, u8)> {
    const DIGITS: &str = "1234567890";
    const SHIFTED_DIGITS: &str = "!@#$%^&*()";
    const OTHERS: &str = "-=[]\\#;'`,./";
    const SHIFTED_OTHERS: &str = "_+{}|~:\"~<>?";
    let find = |set: &str, first: u8| set.find(character).map(|at| first + at as u8);
    Some(match character {
        'a'..='z' => (false, 4 + character as u8 - b'a'),
        'A'..='Z' => (true, 4 + character as u8 - b'A'),
        ' ' => (false, 0x2c),
        _ => find(DIGITS, 0x1e)
            .map(|usage| (false, usage))
            .or_else(|| find(SHIFTED_DIGITS, 0x1e).map(|usage| (true, usage)))
            .or_else(|| find(OTHERS, 0x2d).map(|usage| (false, usage)))
            .or_else(|| find(SHIFTED_OTHERS, 0x2d).map(|usage| (true, usage)))?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_keys() {
        assert_eq!(key_for('a'), Some((false, 4)));
        assert_eq!(key_for('Z'), Some((true, 0x1d)));
        assert_eq!(key_for('0'), Some((false, 0x27)));
        assert_eq!(key_for('\\'), Some((false, 0x31)));
        assert_eq!(key_for('/'), Some((false, 0x38)));
        assert_eq!(key_for('?'), Some((true, 0x38)));
        assert_eq!(key_for('"'), Some((true, 0x34)));
        assert_eq!(key_for('#'), Some((true, 0x20)));
        assert_eq!(key_for('é'), None);
        assert_eq!(named_key("f10").unwrap(), 0x43);
        assert_eq!(named_key("f").unwrap(), 9);
        assert!(named_key("f13").is_err());
        assert!(named_key("").is_err());
    }

    #[test]
    fn explains_mistakes() {
        let front = Front::default();
        let window = Control::default();
        for line in [
            "",
            "dance",
            "key hyper",
            "type é",
            "click 1",
            "screenshot /tmp/x",
        ] {
            assert!(run(line, &front, &window).is_err(), "{line}");
        }
        assert!(run("key alt+f4", &front, &window).is_ok());
    }
}
