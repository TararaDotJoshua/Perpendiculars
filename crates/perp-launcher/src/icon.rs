//! Draws the icon of an app: the guest's own on a tile like those of the Mac's apps, with a badge.
//! The badge is there so that no program of a guest looks like one of the Mac.

use png::{BitDepth, ColorType, Decoder, Encoder, Limits, Transformations};
use std::io::{self, Cursor};

/// The sizes in the file, and macOS's names for them.
const SIZES: [(usize, &[u8; 4]); 4] = [
    (512, b"ic09"),
    (256, b"ic08"),
    (128, b"ic07"),
    (64, b"ic12"),
];
/// How many times to look into each pixel, along a line.
const SAMPLES: usize = 4;

/// Red, green, blue and how much covers what is behind it, each from 0 to 1. The colors are
/// already multiplied by the last one.
type Color = [f32; 4];

/// Makes a file with the icon in several sizes. Without a picture, or with a broken one, the badge
/// is all there is on the tile.
pub fn draw(png: Option<&[u8]>) -> io::Result<Vec<u8>> {
    let picture = png.and_then(Picture::read);
    let mut entries = Vec::new();
    for (size, name) in SIZES {
        let png = encode(size, &paint(picture.as_ref(), size))?;
        entries.extend_from_slice(name);
        entries.extend_from_slice(&length(png.len()).to_be_bytes());
        entries.extend_from_slice(&png);
    }
    let mut file = b"icns".to_vec();
    file.extend_from_slice(&length(entries.len()).to_be_bytes());
    file.append(&mut entries);
    Ok(file)
}

/// Every length counts the name and itself.
fn length(content: usize) -> u32 {
    u32::try_from(content + 8).unwrap_or(u32::MAX)
}

struct Picture {
    width: usize,
    height: usize,
    pixels: Vec<Color>,
}

impl Picture {
    fn read(png: &[u8]) -> Option<Self> {
        const LARGEST: u32 = 1024;
        let limits = Limits { bytes: 16 << 20 };
        let mut decoder = Decoder::new_with_limits(Cursor::new(png), limits);
        decoder
            .set_transformations(Transformations::normalize_to_color8() | Transformations::ALPHA);
        let mut reader = decoder.read_info().ok()?;
        let (width, height) = reader.info().size();
        if width.max(height) > LARGEST {
            return None;
        }
        let mut bytes = vec![0; reader.output_buffer_size()?];
        let frame = reader.next_frame(&mut bytes).ok()?;
        if frame.color_type != ColorType::Rgba {
            return None;
        }
        let pixels = bytes[..frame.buffer_size()]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|pixel| {
                let [red, green, blue, cover] = pixel.map(|part| f32::from(part) / 255.0);
                [red * cover, green * cover, blue * cover, cover]
            })
            .collect();
        Some(Self {
            width: width as usize,
            height: height as usize,
            pixels,
        })
    }

    /// The color at a place from 0 to 1 in a square with the whole picture in its middle.
    fn at(&self, x: f32, y: f32) -> Color {
        let side = self.width.max(self.height) as f32;
        let x = x * side - (side - self.width as f32) / 2.0 - 0.5;
        let y = y * side - (side - self.height as f32) / 2.0 - 0.5;
        let pixel = |x: f32, y: f32| -> Color {
            let is_inside = x >= 0.0 && y >= 0.0 && x < self.width as f32 && y < self.height as f32;
            let index = y.max(0.0) as usize * self.width + x.max(0.0) as usize;
            let pixel = self.pixels.get(index).filter(|_| is_inside);
            pixel.copied().unwrap_or_default()
        };
        let (left, top) = (x.floor(), y.floor());
        let mix = |a: Color, b: Color, part: f32| -> Color {
            std::array::from_fn(|i| a[i] + (b[i] - a[i]) * part)
        };
        mix(
            mix(pixel(left, top), pixel(left + 1.0, top), x - left),
            mix(
                pixel(left, top + 1.0),
                pixel(left + 1.0, top + 1.0),
                x - left,
            ),
            y - top,
        )
    }
}

fn paint(picture: Option<&Picture>, size: usize) -> Vec<u8> {
    let scale = 1.0 / (size * SAMPLES) as f32;
    let mut bytes = Vec::with_capacity(size * size * 4);
    for y in 0..size {
        for x in 0..size {
            let mut sum = Color::default();
            for sample in 0..SAMPLES * SAMPLES {
                let x = ((x * SAMPLES + sample % SAMPLES) as f32 + 0.5) * scale;
                let y = ((y * SAMPLES + sample / SAMPLES) as f32 + 0.5) * scale;
                let color = color(picture, x, y);
                sum.iter_mut()
                    .zip(color)
                    .for_each(|(sum, part)| *sum += part);
            }
            let cover = sum[3] / (SAMPLES * SAMPLES) as f32;
            let byte = |part: f32| (part * 255.0).round().clamp(0.0, 255.0) as u8;
            let rest = sum[3].max(f32::EPSILON);
            bytes.extend(sum[..3].iter().map(|part| byte(part / rest)));
            bytes.push(byte(cover));
        }
    }
    bytes
}

/// What is at a place, from 0 to 1.
fn color(picture: Option<&Picture>, x: f32, y: f32) -> Color {
    // As Apple's templates have it: a tenth of the icon is free on each side.
    const EDGE: f32 = 0.098;
    const ROUND: f32 = 0.185;
    const BADGE: (f32, f32, f32) = (0.79, 0.79, 0.125);

    let (left, top, radius) = BADGE;
    if picture.is_some() {
        let (x, y) = ((x - left) / radius, (y - top) / radius);
        if x.hypot(y) < 1.0 {
            return sign(x, y).unwrap_or([0.16, 0.36, 0.86, 1.0]);
        }
        // Keeps it apart from what is around it.
        if x.hypot(y) < 1.14 {
            return [1.0; 4];
        }
    }
    // How far it is into the corner, if it is in one.
    let into = |place: f32| {
        (EDGE + ROUND - place)
            .max(place - (1.0 - EDGE - ROUND))
            .max(0.0)
    };
    if into(x).hypot(into(y)) > ROUND {
        return Color::default();
    }
    let light = 1.0 - 0.09 * y;
    let tile = [light, light, (light + 0.01).min(1.0), 1.0];
    let Some(picture) = picture else {
        let dark = sign((x - 0.5) / 0.4, (y - 0.5) / 0.4).is_some();
        return if dark { [0.16, 0.36, 0.86, 1.0] } else { tile };
    };
    const SIDE: f32 = 0.56;
    let begin = (1.0 - SIDE) / 2.0;
    let above = picture.at((x - begin) / SIDE, (y - begin) / SIDE);
    std::array::from_fn(|i| above[i] + tile[i] * (1.0 - above[3]))
}

/// Two lines at a right angle, in a circle with the radius 1.
fn sign(x: f32, y: f32) -> Option<Color> {
    const THICK: f32 = 0.09;
    let is_standing = x.abs() < THICK && (-0.55..0.4).contains(&y);
    let is_lying = x.abs() < 0.52 && (y - 0.4).abs() < THICK;
    (is_standing || is_lying).then_some([1.0; 4])
}

fn encode(size: usize, pixels: &[u8]) -> io::Result<Vec<u8>> {
    let mut file = Vec::new();
    let side = u32::try_from(size).map_err(io::Error::other)?;
    let mut encoder = Encoder::new(&mut file, side, side);
    encoder.set_color(ColorType::Rgba);
    encoder.set_depth(BitDepth::Eight);
    encoder.write_header()?.write_image_data(pixels)?;
    Ok(file)
}
