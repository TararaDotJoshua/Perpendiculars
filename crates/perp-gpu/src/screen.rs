//! Draws a machine's picture into a window.

use crate::metal::{Metal, Shot, Texture, copy};
use objc2::MainThreadMarker;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_app_kit::{NSView, NSWindow};
use objc2_core_foundation::CGSize;
use objc2_core_graphics::{
    CGColorSpace, CGDisplayCopyDisplayMode, CGDisplayMode, CGMainDisplayID, kCGColorSpaceSRGB,
};
use objc2_foundation::{NSDictionary, NSNull, NSString, ns_string};
use objc2_metal::{
    MTLBlendFactor, MTLClearColor, MTLCommandBuffer, MTLCommandEncoder, MTLCommandQueue, MTLDevice,
    MTLLibrary, MTLLoadAction, MTLOrigin, MTLPixelFormat, MTLPrimitiveType, MTLRegion,
    MTLRenderCommandEncoder, MTLRenderPassDescriptor, MTLRenderPipelineDescriptor,
    MTLRenderPipelineState, MTLSamplerDescriptor, MTLSamplerMinMagFilter, MTLSamplerState,
    MTLScissorRect, MTLSize, MTLStorageMode, MTLStoreAction, MTLTexture,
};
use objc2_quartz_core::{CAAction, CAAutoresizingMask, CAMetalDrawable, CAMetalLayer};
use perp_devices::gpu::{Frame, Look, Pointer};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::any::Any;
use std::ffi::c_void;
use std::ptr::NonNull;

const FORMAT: MTLPixelFormat = MTLPixelFormat::BGRA8Unorm;

const SHADERS: &str = r"
#include <metal_stdlib>
using namespace metal;

struct Corner {
    float4 place [[position]];
    float2 at;
};

// Left, top, right and bottom of where to draw.
vertex Corner corner(uint number [[vertex_id]], constant float4 &area [[buffer(0)]]) {
    float2 at = float2(number & 1, number >> 1);
    return { float4(mix(area.xy, area.zw, at), 0, 1), at };
}

fragment float4 opaque(Corner in [[stage_in]], texture2d<float> picture [[texture(0)]],
                       sampler how [[sampler(0)]]) {
    return float4(picture.sample(how, in.at).rgb, 1);
}

struct Shape {
    // Left, top, right and bottom of what is there, in the pixels of the window.
    float4 area;
    // How round its corners are, and how opaque everything around it is.
    float radius;
    float edge;
};

fragment float4 shaped(Corner in [[stage_in]], texture2d<float> picture [[texture(0)]],
                       sampler how [[sampler(0)]], constant Shape &shape [[buffer(0)]]) {
    float2 centre = (shape.area.xy + shape.area.zw) / 2;
    float2 beyond = abs(in.place.xy - centre) - (shape.area.zw - shape.area.xy) / 2 + shape.radius;
    float distance = length(max(beyond, 0)) + min(max(beyond.x, beyond.y), 0.0) - shape.radius;
    float inside = saturate(0.5 - distance);
    float4 colour = float4(picture.sample(how, in.at).rgb, 1) * inside;
    return colour + float4(0, 0, 0, shape.edge * (1 - inside));
}

fragment float4 blended(Corner in [[stage_in]], texture2d<float> picture [[texture(0)]],
                        sampler how [[sampler(0)]]) {
    return picture.sample(how, in.at);
}
";

/// Where the picture goes in the window, in its pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Placement {
    /// The size of the window.
    pub window: (u32, u32),
    /// Pixels of the window for one of the picture.
    pub scale: f64,
    pub left: f64,
    pub top: f64,
}

/// The part of the picture that a window of the guest has.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Part {
    /// The size of the Mac's window in its pixels.
    pub window: (u32, u32),
    /// Pixels of the Mac's window for one of the picture.
    pub scale: f64,
    /// Where the Mac's window starts in the picture.
    pub start: (i32, i32),
    /// Left, top, right and bottom of what can be seen, in the pixels of the Mac's window.
    pub seen: [f32; 4],
    /// How round its corners are.
    pub radius: f32,
}

/// What there was to see of a window so far, while others may cover it in the guest's picture.
struct Kept {
    texture: Texture,
    /// Left, top, right and bottom of what has been in the picture at all, in pixels of the guest
    /// from the window's corner.
    seen: [i32; 4],
}

/// What is left of an area without all the others. Each is left, top, right and bottom.
fn without(area: [i32; 4], others: &[[i32; 4]]) -> Vec<[i32; 4]> {
    let mut rest = vec![area];
    for other in others {
        rest = rest
            .into_iter()
            .flat_map(|[left, top, right, bottom]| {
                let [from, to] = [other[0].clamp(left, right), other[2].clamp(left, right)];
                let [above, below] = [other[1].clamp(top, bottom), other[3].clamp(top, bottom)];
                if from >= to || above >= below {
                    return vec![[left, top, right, bottom]];
                }
                vec![
                    [left, top, right, above],
                    [left, above, from, below],
                    [to, above, right, below],
                    [left, below, right, bottom],
                ]
            })
            .filter(|[left, top, right, bottom]| left < right && top < bottom)
            .collect();
    }
    rest
}

/// So little that nobody sees it, but enough for macOS to send the pointer there: programs that
/// draw nothing somewhere do not get it.
const HARDLY: f32 = 0.004;

#[repr(C)]
struct Shape {
    area: [f32; 4],
    radius: f32,
    edge: f32,
    // Metal rounds the size up to that of its largest member.
    unused: [f32; 2],
}

/// How many pictures the Mac's main screen shows in a second, if it says so.
pub fn refresh_rate() -> Option<u32> {
    let mode = CGDisplayCopyDisplayMode(CGMainDisplayID())?;
    let rate = CGDisplayMode::refresh_rate(Some(&mode)).round();
    (1.0..=1000.0).contains(&rate).then_some(rate as u32)
}

/// The Mac's own window behind one of the window library.
pub fn native_window(
    window: &impl HasWindowHandle,
    _: MainThreadMarker,
) -> Result<Retained<NSWindow>, String> {
    let window = view_of(window)?.window();
    window.ok_or_else(|| "the view has no window".into())
}

fn view_of(window: &impl HasWindowHandle) -> Result<&NSView, String> {
    let handle = window.window_handle().map_err(|error| error.to_string())?;
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return Err("this is not a window of macOS".into());
    };
    // SAFETY: the handle has a view, which lives as long as the window that we borrow.
    Ok(unsafe { handle.ns_view.cast().as_ref() })
}

type Pipeline = Retained<ProtocolObject<dyn MTLRenderPipelineState>>;
type Drawable = Retained<ProtocolObject<dyn CAMetalDrawable>>;
type Sampler = Retained<ProtocolObject<dyn MTLSamplerState>>;

pub struct Screen {
    metal: &'static Metal,
    layer: Retained<CAMetalLayer>,
    opaque: Pipeline,
    blended: Pipeline,
    shaped: Pipeline,
    /// Keeps pixels as they are, for whole scales.
    sharp: Sampler,
    smooth: Sampler,
    /// The picture and the pointer, if they came from ordinary memory, and their versions.
    picture: Option<(Texture, u64)>,
    pointer: Option<(Texture, u64)>,
    kept: Option<Kept>,
}

// SAFETY: a Metal layer may be drawn to from any thread. Only the parts that belong to the window are
// for the main thread, and we only touch those in `new`.
unsafe impl Send for Screen {}

impl Screen {
    /// Puts a layer on top of the window. It keeps the window's size by itself.
    pub fn new(window: &impl HasWindowHandle, _: MainThreadMarker) -> Result<Self, String> {
        let metal = Metal::get()?;
        let view = view_of(window)?;
        // The window library would show its own pointers again and again. See `Cursor`.
        if let Some(window) = view.window() {
            window.disableCursorRects();
        }
        view.setWantsLayer(true);
        let parent = view.layer().ok_or("the window has no layer")?;
        let layer = CAMetalLayer::new();
        layer.setDevice(Some(&metal.device));
        layer.setPixelFormat(FORMAT);
        layer.setFramebufferOnly(true);
        layer.setOpaque(true);
        // What Windows and most Linux desktops draw for.
        // SAFETY: reads a constant.
        let colours = unsafe { CGColorSpace::with_name(Some(kCGColorSpaceSRGB)) };
        layer.setColorspace(colours.as_deref());
        layer.setFrame(parent.bounds());
        layer.setAutoresizingMask(
            CAAutoresizingMask::LayerWidthSizable | CAAutoresizingMask::LayerHeightSizable,
        );
        stop_animations(&layer);
        parent.addSublayer(&layer);

        let sampler = |filter| {
            let descriptor = MTLSamplerDescriptor::new();
            descriptor.setMinFilter(filter);
            descriptor.setMagFilter(filter);
            let sampler = metal.device.newSamplerStateWithDescriptor(&descriptor);
            sampler.ok_or("cannot make a sampler")
        };
        let library = metal
            .device
            .newLibraryWithSource_options_error(&NSString::from_str(SHADERS), None)
            .map_err(|error| error.localizedDescription().to_string())?;
        let pipeline = |name: &NSString, blends: bool| {
            let descriptor = MTLRenderPipelineDescriptor::new();
            descriptor
                .setVertexFunction(library.newFunctionWithName(ns_string!("corner")).as_deref());
            descriptor.setFragmentFunction(library.newFunctionWithName(name).as_deref());
            // SAFETY: there is always a first one.
            let target = unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(0) };
            target.setPixelFormat(FORMAT);
            if blends {
                // The colours are already multiplied with their opacity.
                target.setBlendingEnabled(true);
                target.setSourceRGBBlendFactor(MTLBlendFactor::One);
                target.setSourceAlphaBlendFactor(MTLBlendFactor::One);
                target.setDestinationRGBBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
                target.setDestinationAlphaBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
            }
            metal
                .device
                .newRenderPipelineStateWithDescriptor_error(&descriptor)
                .map_err(|error| error.localizedDescription().to_string())
        };
        Ok(Self {
            metal,
            opaque: pipeline(ns_string!("opaque"), false)?,
            blended: pipeline(ns_string!("blended"), true)?,
            shaped: pipeline(ns_string!("shaped"), false)?,
            sharp: sampler(MTLSamplerMinMagFilter::Nearest)?,
            smooth: sampler(MTLSamplerMinMagFilter::Linear)?,
            layer,
            picture: None,
            pointer: None,
            kept: None,
        })
    }

    /// Waits until the window can take another picture. Then asks for what to draw and where, and
    /// draws it, with the pointer if that is wanted. Returns false if there was nothing to draw to.
    pub fn draw<'a>(
        &mut self,
        window: (u32, u32),
        latest: impl FnOnce() -> Option<(&'a Look, Placement, bool)>,
    ) -> bool {
        autoreleasepool(|_| {
            self.next(window)
                .and_then(|drawable| self.draw_to(&drawable, latest()))
                .is_some()
        })
    }

    /// Lets what is behind the window show through where [`Part`] leaves room.
    pub fn set_transparent(&self, _: MainThreadMarker) {
        self.layer.setOpaque(false);
    }

    /// Remembers what the picture has of this window outside of `covers`, which other windows hide
    /// there: left, top, right and bottom of each. From then on, `draw_part` shows that instead of
    /// the picture, until `forget`. On the Mac, the windows may already be elsewhere. What they hide
    /// from the start may still be in the picture from `before`.
    pub fn keep(
        &mut self,
        look: &Look,
        before: Option<&dyn Frame>,
        part: &Part,
        covers: &[[i32; 4]],
    ) -> bool {
        autoreleasepool(|_| self.keep_part(look, before, part, covers).is_some())
    }

    /// Says whether there was anything to forget.
    pub fn forget(&mut self) -> bool {
        self.kept.take().is_some()
    }

    fn keep_part(
        &mut self,
        look: &Look,
        before: Option<&dyn Frame>,
        part: &Part,
        covers: &[[i32; 4]],
    ) -> Option<()> {
        let picture = self.picture(look)?;
        let side = |pixels: u32| (f64::from(pixels) / part.scale).round() as u32;
        let size = (side(part.window.0), side(part.window.1));
        let format = picture.0.pixelFormat();
        let is_new = self.kept.as_ref().is_none_or(|kept| {
            kept.texture.size() != size || kept.texture.0.pixelFormat() != format
        });
        let (left, top) = part.start;
        let (width, height) = (size.0 as i32, size.1 as i32);
        // What of the window is on the guest's screen.
        let visible = [
            left.max(0),
            top.max(0),
            left.saturating_add(width).min(picture.size().0 as i32),
            top.saturating_add(height).min(picture.size().1 as i32),
        ];
        let seen = [
            visible[0] - left,
            visible[1] - top,
            visible[2] - left,
            visible[3] - top,
        ];
        let is_there = visible[0] < visible[2] && visible[1] < visible[3];
        if is_new {
            let texture = self.metal.texture(format, size, MTLStorageMode::Private)?;
            let seen = if is_there { seen } else { [0; 4] };
            self.kept = Some(Kept { texture, seen });
        }
        let kept = self.kept.as_mut()?;
        if !is_there {
            return Some(());
        }
        let commands = self.metal.queue.commandBuffer()?;
        if is_new {
            let before = before.and_then(|frame| {
                let frame: &dyn Any = frame;
                let old = &frame.downcast_ref::<Shot>()?.texture;
                let is_same = old.size() == picture.size() && old.0.pixelFormat() == format;
                is_same.then_some(old)
            });
            // Even what covers it is better than nothing.
            let old = before.unwrap_or(&picture);
            copy(&commands, old, &kept.texture, part.start, &[visible])?;
        }
        let parts = without(visible, covers);
        copy(&commands, &picture, &kept.texture, part.start, &parts)?;
        commands.commit();
        kept.seen = if kept.seen[0] >= kept.seen[2] {
            seen
        } else {
            [
                kept.seen[0].min(seen[0]),
                kept.seen[1].min(seen[1]),
                kept.seen[2].max(seen[2]),
                kept.seen[3].max(seen[3]),
            ]
        };
        Some(())
    }

    /// Like [`draw`](Self::draw), but only a part of the picture, and never the pointer.
    pub fn draw_part(&mut self, look: &Look, part: &Part) -> bool {
        autoreleasepool(|_| {
            self.next(part.window)
                .and_then(|drawable| self.draw_part_to(&drawable, look, part))
                .is_some()
        })
    }

    /// Waits until the window can take another picture of this size.
    fn next(&self, (width, height): (u32, u32)) -> Option<Drawable> {
        if width == 0 || height == 0 {
            return None;
        }
        self.layer.setDrawableSize(CGSize {
            width: width.into(),
            height: height.into(),
        });
        self.layer.nextDrawable()
    }

    fn draw_part_to(
        &mut self,
        drawable: &ProtocolObject<dyn CAMetalDrawable>,
        look: &Look,
        part: &Part,
    ) -> Option<()> {
        let kept = self
            .kept
            .as_ref()
            .map(|kept| (kept.texture.clone(), kept.seen));
        let (texture, start, seen) = match kept {
            Some((texture, seen)) => (texture, (0, 0), Some(seen)),
            None => (self.picture(look)?, part.start, None),
        };
        let commands = self.metal.queue.commandBuffer()?;
        let encoder = commands.renderCommandEncoderWithDescriptor(&pass_to(drawable, 0.0))?;
        if let Some(seen) = seen {
            let side = |pixels: i32, most: u32| {
                ((f64::from(pixels) * part.scale).round().max(0.0) as usize).min(most as usize)
            };
            let (x, y) = (side(seen[0], part.window.0), side(seen[1], part.window.1));
            encoder.setScissorRect(MTLScissorRect {
                x,
                y,
                width: side(seen[2], part.window.0).saturating_sub(x),
                height: side(seen[3], part.window.1).saturating_sub(y),
            });
        }
        let sampler = if part.scale.fract() == 0.0 {
            &self.sharp
        } else {
            &self.smooth
        };
        let shape = Shape {
            area: part.seen,
            radius: part.radius,
            edge: HARDLY,
            unused: [0.0; 2],
        };
        // SAFETY: the shader reads one sampler and one `Shape`.
        unsafe {
            encoder.setFragmentSamplerState_atIndex(Some(sampler), 0);
            encoder.setFragmentBytes_length_atIndex(
                NonNull::from(&shape).cast::<c_void>(),
                size_of_val(&shape),
                0,
            );
        }
        encoder.setRenderPipelineState(&self.shaped);
        let place = Placement {
            window: part.window,
            scale: part.scale,
            left: -f64::from(start.0) * part.scale,
            top: -f64::from(start.1) * part.scale,
        };
        put(&encoder, &texture, &place, [0.0, 0.0], texture.size());
        encoder.endEncoding();
        commands.presentDrawable(ProtocolObject::from_ref(drawable));
        commands.commit();
        Some(())
    }

    fn draw_to(
        &mut self,
        drawable: &ProtocolObject<dyn CAMetalDrawable>,
        latest: Option<(&Look, Placement, bool)>,
    ) -> Option<()> {
        let commands = self.metal.queue.commandBuffer()?;
        let encoder = commands.renderCommandEncoderWithDescriptor(&pass_to(drawable, 1.0))?;
        if let Some((look, place, shows_pointer)) = latest {
            let sampler = if place.scale.fract() == 0.0 {
                &self.sharp
            } else {
                &self.smooth
            };
            // SAFETY: the shaders read one sampler.
            unsafe { encoder.setFragmentSamplerState_atIndex(Some(sampler), 0) };
            let (width, height) = look.size();
            if let Some(texture) = self.picture(look) {
                encoder.setRenderPipelineState(&self.opaque);
                put(&encoder, &texture, &place, [0.0, 0.0], (width, height));
            }
            if shows_pointer && let Some(texture) = self.pointer(look) {
                // Drivers give positions left of and above the picture as negative numbers.
                let start = |at: u32, hot: u32| f64::from(at as i32) - f64::from(hot);
                let start = [
                    start(look.position.0, look.pointer.hot.0),
                    start(look.position.1, look.pointer.hot.1),
                ];
                encoder.setRenderPipelineState(&self.blended);
                put(&encoder, &texture, &place, start, texture.size());
            }
        }
        encoder.endEncoding();
        commands.presentDrawable(ProtocolObject::from_ref(drawable));
        commands.commit();
        Some(())
    }

    fn picture(&mut self, look: &Look) -> Option<Texture> {
        if let Some(frame) = &look.frame {
            let frame: &dyn Any = frame.as_ref();
            if let Some(shot) = frame.downcast_ref::<Shot>() {
                self.picture = None;
                return Some(shot.texture.clone());
            }
        }
        let version = look.picture_version;
        if self.picture.as_ref().is_none_or(|(_, old)| *old != version) {
            let read = look.frame.as_ref().map(|frame| frame.read());
            let pixels = read.as_ref().unwrap_or(&look.picture.pixels);
            self.picture = Some((self.upload(look.size(), pixels)?, version));
        }
        self.picture.as_ref().map(|(texture, _)| texture.clone())
    }

    fn pointer(&mut self, look: &Look) -> Option<Texture> {
        let version = look.pointer_version;
        if self.pointer.as_ref().is_none_or(|(_, old)| *old != version) {
            let Pointer { width, height, .. } = look.pointer;
            let pixels: Vec<_> = look.pointer.pixels.iter().copied().map(multiply).collect();
            self.pointer = Some((self.upload((width, height), &pixels)?, version));
        }
        self.pointer.as_ref().map(|(texture, _)| texture.clone())
    }

    /// Always to a new texture, because the graphics card may still draw the last one.
    fn upload(&self, size: (u32, u32), pixels: &[u32]) -> Option<Texture> {
        let (width, height) = (size.0 as usize, size.1 as usize);
        if pixels.is_empty() || pixels.len() != width.checked_mul(height)? {
            return None;
        }
        let texture = self.metal.texture(FORMAT, size, MTLStorageMode::Shared)?;
        let region = MTLRegion {
            origin: MTLOrigin { x: 0, y: 0, z: 0 },
            size: MTLSize {
                width,
                height,
                depth: 1,
            },
        };
        // SAFETY: there are as many pixels as the texture has, and nobody else uses it yet.
        unsafe {
            texture.0.replaceRegion_mipmapLevel_withBytes_bytesPerRow(
                region,
                0,
                NonNull::from(pixels).cast::<c_void>(),
                width * 4,
            );
        }
        Some(texture)
    }
}

/// Starts with black, as opaque as `alpha` says.
fn pass_to(
    drawable: &ProtocolObject<dyn CAMetalDrawable>,
    alpha: f64,
) -> Retained<MTLRenderPassDescriptor> {
    let pass = MTLRenderPassDescriptor::new();
    // SAFETY: there is always a first one.
    let target = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
    target.setTexture(Some(&drawable.texture()));
    target.setLoadAction(MTLLoadAction::Clear);
    target.setClearColor(MTLClearColor {
        red: 0.0,
        green: 0.0,
        blue: 0.0,
        alpha,
    });
    target.setStoreAction(MTLStoreAction::Store);
    pass
}

/// Draws a texture. `start` and `size` are in the picture's pixels.
fn put(
    encoder: &ProtocolObject<dyn MTLRenderCommandEncoder>,
    texture: &Texture,
    place: &Placement,
    start: [f64; 2],
    size: (u32, u32),
) {
    let corners = corners(place, start, size);
    // SAFETY: the shaders read four numbers and one texture, and there are four corners.
    unsafe {
        encoder.setVertexBytes_length_atIndex(
            NonNull::from(&corners).cast::<c_void>(),
            size_of_val(&corners),
            0,
        );
        encoder.setFragmentTexture_atIndex(Some(&texture.0), 0);
        encoder.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::TriangleStrip, 0, 4);
    }
}

/// Left, top, right and bottom in Metal's terms: from -1 to 1, and up.
fn corners(place: &Placement, start: [f64; 2], size: (u32, u32)) -> [f32; 4] {
    let x = |x: f64| {
        let x = place.left + x * place.scale;
        (x / f64::from(place.window.0) * 2.0 - 1.0) as f32
    };
    let y = |y: f64| {
        let y = place.top + y * place.scale;
        (1.0 - y / f64::from(place.window.1) * 2.0) as f32
    };
    [
        x(start[0]),
        y(start[1]),
        x(start[0] + f64::from(size.0)),
        y(start[1] + f64::from(size.1)),
    ]
}

/// Multiplies the colours of a pixel with its opacity.
fn multiply(pixel: u32) -> u32 {
    let opacity = pixel >> 24;
    let part = |shift: u32| (((pixel >> shift & 0xff) * opacity + 127) / 255) << shift;
    opacity << 24 | part(0) | part(8) | part(16)
}

/// Otherwise the picture would glide to a new size after the window has it.
fn stop_animations(layer: &CAMetalLayer) {
    let none = NSNull::null();
    let none: &ProtocolObject<dyn CAAction> = ProtocolObject::from_ref(&*none);
    let names = [
        ns_string!("bounds"),
        ns_string!("position"),
        ns_string!("contents"),
    ];
    let actions = NSDictionary::from_slices(&names, &[none; 3]);
    layer.setActions(Some(&actions));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_corners() {
        let place = Placement {
            window: (200, 100),
            scale: 2.0,
            left: 50.0,
            top: 0.0,
        };
        assert_eq!(
            corners(&place, [0.0, 0.0], (50, 50)),
            [-0.5, 1.0, 0.5, -1.0]
        );
        assert_eq!(
            corners(&place, [-25.0, 25.0], (50, 25)),
            [-1.0, 0.0, 0.0, -1.0]
        );
    }

    #[test]
    fn areas_are_what_the_others_leave() {
        let area = [0, 0, 100, 50];
        assert_eq!(without(area, &[]), [area]);
        assert_eq!(
            without(area, &[[100, 0, 200, 50], [20, 20, 20, 30]]),
            [area]
        );
        assert!(without(area, &[[-5, -5, 60, 80], [60, 0, 100, 50]]).is_empty());
        assert_eq!(
            without(area, &[[10, 20, 30, 40]]),
            [
                [0, 0, 100, 20],
                [0, 20, 10, 40],
                [30, 20, 100, 40],
                [0, 40, 100, 50]
            ]
        );
        assert_eq!(without(area, &[[-10, -10, 40, 90]]), [[40, 0, 100, 50]]);
    }

    #[test]
    fn multiplies_with_the_opacity() {
        assert_eq!(multiply(0xff12_3456), 0xff12_3456);
        assert_eq!(multiply(0x0012_3456), 0);
        assert_eq!(multiply(0x80ff_0080), 0x8080_0040);
    }
}
