//! Keeps the list of the guest's programs, so that the Mac can show and open them.
//!
//! Names and icons come from the guest. So names lose what could mislead people or other programs,
//! and icons are drawn anew from their pixels.

use perp_agent_host::Host;
use perp_config::Bundle;
use perp_config::apps::{App, AppList};
use perp_proto::control::Reporter;
use std::collections::HashSet;
use std::fs;
use std::io::{self, Cursor};
use std::sync::{Arc, Mutex, PoisonError};

/// The largest side of an icon.
const LARGEST_ICON: u32 = 256;
const LONGEST_NAME: usize = 100;
const LONGEST_ID: usize = 1000;

pub struct Catalog {
    bundle: Bundle,
    host: Arc<Host>,
    /// Hears about new lists.
    reporter: Arc<Reporter>,
    /// One refresh at a time.
    turn: Mutex<()>,
}

impl Catalog {
    pub fn new(bundle: Bundle, host: Arc<Host>, reporter: Arc<Reporter>) -> Arc<Self> {
        let turn = Mutex::default();
        let catalog = Arc::new(Self {
            bundle,
            host,
            reporter,
            turn,
        });
        let weak = Arc::downgrade(&catalog);
        catalog.host.watch_apps(Arc::new(move |fingerprint| {
            let Some(catalog) = weak.upgrade() else {
                return;
            };
            let has_it = catalog
                .load()
                .is_ok_and(|list| list.fingerprint == fingerprint);
            if !has_it {
                // The agent cannot bring anything before this returns.
                std::thread::spawn(move || {
                    if let Err(error) = catalog.refresh_to(fingerprint) {
                        eprintln!("cannot list the programs: {error}");
                    }
                });
            }
        }));
        catalog
    }

    fn load(&self) -> io::Result<AppList> {
        Ok(AppList::load(&self.bundle)?.unwrap_or_default())
    }

    /// Gets the list again, even if nothing seems to have changed.
    pub fn refresh(&self) -> io::Result<()> {
        self.refresh_to(self.load().unwrap_or_default().fingerprint)
    }

    fn refresh_to(&self, fingerprint: String) -> io::Result<()> {
        let _turn = self.turn.lock().unwrap_or_else(PoisonError::into_inner);
        let folder = self.bundle.apps();
        fs::create_dir_all(&folder)?;
        let mut apps = Vec::new();
        for app in self.host.apps()? {
            let name = clean(&app.name);
            if name.is_empty() || app.id.is_empty() || app.id.len() > LONGEST_ID {
                continue;
            }
            // Without a good one, it has none.
            let icon = app.icon.and_then(|icon| redraw(&icon));
            let icon = match icon {
                Some(icon) => {
                    let file = format!("{:016x}.png", hash(&icon));
                    let path = folder.join(&file);
                    if !path.exists() {
                        fs::write(path, icon)?;
                    }
                    Some(file)
                }
                None => None,
            };
            let id = app.id;
            apps.push(App { id, name, icon });
        }
        apps.sort_by_cached_key(|app| (app.name.to_lowercase(), app.id.clone()));
        let list = AppList { fingerprint, apps };
        // Whoever reads it gets the old one or the new one, and either finds its icons.
        let new = folder.join("list.new");
        fs::write(&new, serde_json::to_vec_pretty(&list)?)?;
        let is_new = self.load().ok().as_ref() != Some(&list);
        fs::rename(new, self.bundle.app_list())?;
        let used: HashSet<_> = list
            .apps
            .iter()
            .filter_map(|app| app.icon.as_ref())
            .collect();
        for entry in fs::read_dir(folder)?.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".png") && !used.contains(&name) {
                fs::remove_file(entry.path())?;
            }
        }
        if is_new {
            self.reporter.apps_changed();
        }
        Ok(())
    }

    /// Opens a program from the list, and nothing else, or what the guest has for the files.
    pub fn open(&self, id: Option<String>, files: Vec<String>) -> io::Result<()> {
        if let Some(id) = &id
            && !self.load()?.apps.iter().any(|app| app.id == *id)
        {
            let reason = "the guest has no such program";
            return Err(io::Error::new(io::ErrorKind::NotFound, reason));
        }
        self.host.open(id, files)
    }
}

/// A name without line breaks and without marks that would turn the text around it.
fn clean(name: &str) -> String {
    let is_fine = |letter: &char| {
        let turns = matches!(letter, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}');
        !letter.is_control() && !turns
    };
    let name: String = name.chars().filter(is_fine).take(LONGEST_NAME).collect();
    name.trim().to_owned()
}

/// The same picture as a file of our own making, or nothing if it is none or too large.
fn redraw(png: &[u8]) -> Option<Vec<u8>> {
    let limits = png::Limits { bytes: 4 << 20 };
    let mut decoder = png::Decoder::new_with_limits(Cursor::new(png), limits);
    decoder.set_transformations(
        png::Transformations::normalize_to_color8() | png::Transformations::ALPHA,
    );
    let mut reader = decoder.read_info().ok()?;
    let (width, height) = reader.info().size();
    if width > LARGEST_ICON || height > LARGEST_ICON {
        return None;
    }
    let mut pixels = vec![0; reader.output_buffer_size()?];
    let frame = reader.next_frame(&mut pixels).ok()?;
    if frame.color_type != png::ColorType::Rgba {
        return None;
    }
    let mut file = Vec::new();
    let mut encoder = png::Encoder::new(&mut file, width, height);
    encoder.set_color(png::ColorType::Rgba);
    let mut writer = encoder.write_header().ok()?;
    writer
        .write_image_data(&pixels[..frame.buffer_size()])
        .ok()?;
    writer.finish().ok()?;
    Some(file)
}

/// FNV-1a: only has to be another number for another icon.
fn hash(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut file = Vec::new();
        let mut encoder = png::Encoder::new(&mut file, width, height);
        encoder.set_color(png::ColorType::Rgb);
        encoder
            .add_text_chunk("Comment".into(), "hello".into())
            .unwrap();
        let pixels = vec![7; (width * height * 3) as usize];
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&pixels).unwrap();
        writer.finish().unwrap();
        file
    }

    #[test]
    fn icons_keep_only_their_pixels() {
        let icon = redraw(&png(3, 2)).unwrap();
        assert!(!icon.windows(5).any(|part| part == b"hello"));
        let mut reader = png::Decoder::new(Cursor::new(&icon)).read_info().unwrap();
        assert_eq!(reader.info().size(), (3, 2));
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        reader.next_frame(&mut pixels).unwrap();
        assert_eq!(pixels, [7, 7, 7, 255].repeat(6));
        assert_eq!(redraw(&png(257, 1)), None);
        assert_eq!(redraw(b"MZ"), None);
        assert_eq!(redraw(&icon[..icon.len() / 2]), None);
    }

    #[test]
    fn names_are_one_line_of_plain_text() {
        assert_eq!(clean(" Note\npad\u{202e}gpj.exe "), "Notepadgpj.exe");
        assert_eq!(clean("Блокнот"), "Блокнот");
        assert_eq!(clean(&"a".repeat(500)).len(), LONGEST_NAME);
    }
}
