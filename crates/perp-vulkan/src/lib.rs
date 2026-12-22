//! A Vulkan driver that hands everything to MoltenVK, except for what does not work there. Without
//! it, Mesa's OpenGL draws nothing. The render server loads it again for each program of the guest.
//!
//! - MoltenVK can check the bounds of buffers in shaders. For arrays of buffers it then writes
//!   shaders that Metal refuses, and Mesa puts all of its constants into such arrays. So this hides
//!   the feature.
//! - In OpenGL, the last corner of a triangle decides about flat colours, and in Metal the first one.
//!   Mesa would send all triangles through a geometry shader for that, which is slow and does not
//!   work in all cases. So this promises to use the last corner, but uses the first. That only shows
//!   where corners of a flat triangle have different colours.
//! - MoltenVK either cuts off what lies before or behind the depth range, or moves it into the range.
//!   Only its name for that differs from the extension that Mesa wants for OpenGL 3.2 and later.
//! - OpenGL 3.3 has corners with coordinates of 10 bits in eight variants. MoltenVK has the two that
//!   programs use. The others get the closest of them: whole numbers become fractions of the largest
//!   one, and red and blue are swapped.
//!
//! Geometry shaders stay off: MoltenVK offers them, but with limits of zero, and translates many of them
//! wrongly. With these limits, OpenGL programs get an ordinary error for such a shader. With higher
//! ones, the shader would end the whole connection to the graphics card.
#![allow(unsafe_code)]

use ash::vk;
use std::ffi::{CStr, CString, OsStr, c_char, c_void};
use std::mem::transmute;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::ptr::null_mut;
use std::sync::OnceLock;

type Function = vk::PFN_vkVoidFunction;
type GetForInstance = unsafe extern "system" fn(vk::Instance, *const c_char) -> Function;
type Negotiate = unsafe extern "system" fn(*mut u32) -> vk::Result;

/// The extensions that this adds.
const ADDED: [vk::ExtensionProperties; 2] = [
    extension(
        vk::EXT_PROVOKING_VERTEX_NAME,
        vk::EXT_PROVOKING_VERTEX_SPEC_VERSION,
    ),
    extension(
        vk::EXT_DEPTH_CLIP_ENABLE_NAME,
        vk::EXT_DEPTH_CLIP_ENABLE_SPEC_VERSION,
    ),
];

const fn extension(name: &CStr, spec_version: u32) -> vk::ExtensionProperties {
    let mut extension = vk::ExtensionProperties {
        extension_name: [0; vk::MAX_EXTENSION_NAME_SIZE],
        spec_version,
    };
    let name = name.to_bytes();
    let mut at = 0;
    while at < name.len() {
        extension.extension_name[at] = name[at] as c_char;
        at += 1;
    }
    extension
}

struct Driver {
    negotiate: Negotiate,
    get: GetForInstance,
    get_for_physical_device: GetForInstance,
}

fn driver() -> Option<&'static Driver> {
    static DRIVER: OnceLock<Option<Driver>> = OnceLock::new();
    DRIVER.get_or_init(load).as_ref()
}

fn load() -> Option<Driver> {
    // SAFETY: only asks where this function is. The answer lives as long as this library.
    let own = unsafe {
        let mut found: libc::Dl_info = std::mem::zeroed();
        if libc::dladdr(load as *const c_void, &mut found) == 0 {
            return None;
        }
        CStr::from_ptr(found.dli_fname)
    };
    let folder = Path::new(OsStr::from_bytes(own.to_bytes())).parent()?;
    let path = folder.join("MoltenVK.framework/MoltenVK");
    let path = CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: MoltenVK has these functions with these types, as the Vulkan loader expects them of
    // every driver. It stays loaded for good.
    unsafe {
        let library = libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
        if library.is_null() {
            eprintln!("cannot load MoltenVK");
            return None;
        }
        let find = |name: &CStr| {
            let function = libc::dlsym(library, name.as_ptr());
            (!function.is_null()).then_some(function)
        };
        let negotiate = find(c"vk_icdNegotiateLoaderICDInterfaceVersion")?;
        let get = find(c"vk_icdGetInstanceProcAddr")?;
        let get_for_physical_device = find(c"vk_icdGetPhysicalDeviceProcAddr").unwrap_or(get);
        Some(Driver {
            negotiate: transmute::<*mut c_void, Negotiate>(negotiate),
            get: transmute::<*mut c_void, GetForInstance>(get),
            get_for_physical_device: transmute::<*mut c_void, GetForInstance>(
                get_for_physical_device,
            ),
        })
    }
}

/// # Safety
///
/// Only for the Vulkan loader, as its documentation says.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn vk_icdNegotiateLoaderICDInterfaceVersion(
    version: *mut u32,
) -> vk::Result {
    match driver() {
        // SAFETY: what the loader promises to us, it promises to MoltenVK.
        Some(driver) => unsafe { (driver.negotiate)(version) },
        None => vk::Result::ERROR_INITIALIZATION_FAILED,
    }
}

/// # Safety
///
/// Only for the Vulkan loader, as its documentation says.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn vk_icdGetInstanceProcAddr(
    instance: vk::Instance,
    name: *const c_char,
) -> Function {
    // SAFETY: as above.
    unsafe { find(driver()?.get, instance, name) }
}

/// # Safety
///
/// Only for the Vulkan loader, as its documentation says.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn vk_icdGetPhysicalDeviceProcAddr(
    instance: vk::Instance,
    name: *const c_char,
) -> Function {
    // SAFETY: as above.
    unsafe { find(driver()?.get_for_physical_device, instance, name) }
}

/// MoltenVK's functions that ours stand in front of. Some have two names, but they do the same.
static FEATURES: OnceLock<vk::PFN_vkGetPhysicalDeviceFeatures2> = OnceLock::new();
static PROPERTIES: OnceLock<vk::PFN_vkGetPhysicalDeviceProperties2> = OnceLock::new();
static EXTENSIONS: OnceLock<vk::PFN_vkEnumerateDeviceExtensionProperties> = OnceLock::new();
static CREATE_DEVICE: OnceLock<vk::PFN_vkCreateDevice> = OnceLock::new();
static FORMAT: OnceLock<vk::PFN_vkGetPhysicalDeviceFormatProperties> = OnceLock::new();
static FORMAT_2: OnceLock<vk::PFN_vkGetPhysicalDeviceFormatProperties2> = OnceLock::new();
static GET_FOR_DEVICE: OnceLock<vk::PFN_vkGetDeviceProcAddr> = OnceLock::new();
static CREATE_PIPELINES: OnceLock<vk::PFN_vkCreateGraphicsPipelines> = OnceLock::new();

/// Keeps MoltenVK's function and gives ours.
macro_rules! replace {
    ($theirs:ident, $place:ident, $type:ty, $ours:expr) => {{
        $place.get_or_init(|| transmute::<unsafe extern "system" fn(), $type>($theirs));
        transmute::<$type, Function>($ours)
    }};
}

/// # Safety
///
/// `get` has to be one of MoltenVK's functions, and the rest what the loader passed for it.
unsafe fn find(get: GetForInstance, instance: vk::Instance, name: *const c_char) -> Function {
    // SAFETY: the caller promises it, and Vulkan says which type belongs to which name.
    unsafe {
        let theirs = get(instance, name)?;
        if name.is_null() {
            return Some(theirs);
        }
        match CStr::from_ptr(name).to_bytes() {
            b"vkGetPhysicalDeviceFeatures2" | b"vkGetPhysicalDeviceFeatures2KHR" => {
                replace!(
                    theirs,
                    FEATURES,
                    vk::PFN_vkGetPhysicalDeviceFeatures2,
                    features
                )
            }
            b"vkGetPhysicalDeviceProperties2" | b"vkGetPhysicalDeviceProperties2KHR" => replace!(
                theirs,
                PROPERTIES,
                vk::PFN_vkGetPhysicalDeviceProperties2,
                properties
            ),
            b"vkGetPhysicalDeviceFormatProperties" => replace!(
                theirs,
                FORMAT,
                vk::PFN_vkGetPhysicalDeviceFormatProperties,
                format
            ),
            b"vkGetPhysicalDeviceFormatProperties2"
            | b"vkGetPhysicalDeviceFormatProperties2KHR" => {
                replace!(
                    theirs,
                    FORMAT_2,
                    vk::PFN_vkGetPhysicalDeviceFormatProperties2,
                    format_2
                )
            }
            b"vkEnumerateDeviceExtensionProperties" => replace!(
                theirs,
                EXTENSIONS,
                vk::PFN_vkEnumerateDeviceExtensionProperties,
                extensions
            ),
            b"vkCreateDevice" => {
                replace!(theirs, CREATE_DEVICE, vk::PFN_vkCreateDevice, create_device)
            }
            b"vkGetDeviceProcAddr" => {
                replace!(
                    theirs,
                    GET_FOR_DEVICE,
                    vk::PFN_vkGetDeviceProcAddr,
                    get_for_device
                )
            }
            b"vkCreateGraphicsPipelines" => replace!(
                theirs,
                CREATE_PIPELINES,
                vk::PFN_vkCreateGraphicsPipelines,
                create_pipelines
            ),
            _ => Some(theirs),
        }
    }
}

unsafe extern "system" fn get_for_device(device: vk::Device, name: *const c_char) -> Function {
    // SAFETY: the caller passes a valid device and a name, and Vulkan says which type belongs to it.
    unsafe {
        let theirs = GET_FOR_DEVICE.get()?(device, name)?;
        match CStr::from_ptr(name).to_bytes() {
            b"vkCreateGraphicsPipelines" => replace!(
                theirs,
                CREATE_PIPELINES,
                vk::PFN_vkCreateGraphicsPipelines,
                create_pipelines
            ),
            _ => Some(theirs),
        }
    }
}

/// Calls `visit` with each structure of a list.
///
/// # Safety
///
/// `first` has to be the start of a valid list.
unsafe fn each(first: *mut c_void, mut visit: impl FnMut(*mut vk::BaseOutStructure<'_>)) {
    let mut place = first.cast::<vk::BaseOutStructure<'_>>();
    while !place.is_null() {
        visit(place);
        // SAFETY: the caller promises it.
        place = unsafe { (*place).p_next };
    }
}

unsafe extern "system" fn features(
    device: vk::PhysicalDevice,
    features: *mut vk::PhysicalDeviceFeatures2<'_>,
) {
    let Some(get) = FEATURES.get() else {
        return;
    };
    // SAFETY: the caller passes a valid device and list. The type of each structure is in its first
    // field.
    unsafe {
        get(device, features);
        each(features.cast(), |place| match (*place).s_type {
            vk::StructureType::PHYSICAL_DEVICE_ROBUSTNESS_2_FEATURES_EXT => {
                let robustness = place.cast::<vk::PhysicalDeviceRobustness2FeaturesEXT<'_>>();
                (*robustness).robust_buffer_access2 = vk::FALSE;
            }
            vk::StructureType::PHYSICAL_DEVICE_PROVOKING_VERTEX_FEATURES_EXT => {
                let vertex = place.cast::<vk::PhysicalDeviceProvokingVertexFeaturesEXT<'_>>();
                (*vertex).provoking_vertex_last = vk::TRUE;
                (*vertex).transform_feedback_preserves_provoking_vertex = vk::FALSE;
            }
            vk::StructureType::PHYSICAL_DEVICE_DEPTH_CLIP_ENABLE_FEATURES_EXT => {
                let clip = place.cast::<vk::PhysicalDeviceDepthClipEnableFeaturesEXT<'_>>();
                (*clip).depth_clip_enable = vk::TRUE;
            }
            // `create_pipelines` has to know it.
            vk::StructureType::PHYSICAL_DEVICE_EXTENDED_DYNAMIC_STATE_3_FEATURES_EXT => {
                let dynamic =
                    place.cast::<vk::PhysicalDeviceExtendedDynamicState3FeaturesEXT<'_>>();
                (*dynamic).extended_dynamic_state3_depth_clamp_enable = vk::FALSE;
                (*dynamic).extended_dynamic_state3_depth_clip_enable = vk::FALSE;
            }
            _ => {}
        });
    }
}

unsafe extern "system" fn properties(
    device: vk::PhysicalDevice,
    properties: *mut vk::PhysicalDeviceProperties2<'_>,
) {
    let Some(get) = PROPERTIES.get() else {
        return;
    };
    // SAFETY: as in `features`.
    unsafe {
        get(device, properties);
        each(properties.cast(), |place| {
            if (*place).s_type == vk::StructureType::PHYSICAL_DEVICE_PROVOKING_VERTEX_PROPERTIES_EXT
            {
                let vertex = place.cast::<vk::PhysicalDeviceProvokingVertexPropertiesEXT<'_>>();
                (*vertex).provoking_vertex_mode_per_pipeline = vk::TRUE;
                (*vertex).transform_feedback_preserves_triangle_fan_provoking_vertex = vk::FALSE;
            }
        });
    }
}

/// What Metal has instead of a format for corners.
fn substitute(format: vk::Format) -> Option<vk::Format> {
    match format {
        vk::Format::A2B10G10R10_USCALED_PACK32
        | vk::Format::A2R10G10B10_USCALED_PACK32
        | vk::Format::A2R10G10B10_UNORM_PACK32 => Some(vk::Format::A2B10G10R10_UNORM_PACK32),
        vk::Format::A2B10G10R10_SSCALED_PACK32
        | vk::Format::A2R10G10B10_SSCALED_PACK32
        | vk::Format::A2R10G10B10_SNORM_PACK32 => Some(vk::Format::A2B10G10R10_SNORM_PACK32),
        _ => None,
    }
}

unsafe extern "system" fn format(
    device: vk::PhysicalDevice,
    format: vk::Format,
    properties: *mut vk::FormatProperties,
) {
    let Some(get) = FORMAT.get() else {
        return;
    };
    // SAFETY: the caller passes a valid device and place.
    unsafe {
        get(device, format, properties);
        if substitute(format).is_some() {
            (*properties).buffer_features |= vk::FormatFeatureFlags::VERTEX_BUFFER;
        }
    }
}

unsafe extern "system" fn format_2(
    device: vk::PhysicalDevice,
    format: vk::Format,
    properties: *mut vk::FormatProperties2<'_>,
) {
    let Some(get) = FORMAT_2.get() else {
        return;
    };
    // SAFETY: as in `features`.
    unsafe {
        get(device, format, properties);
        if substitute(format).is_none() {
            return;
        }
        let basic = &mut (*properties).format_properties;
        basic.buffer_features |= vk::FormatFeatureFlags::VERTEX_BUFFER;
        each(properties.cast(), |place| {
            if (*place).s_type == vk::StructureType::FORMAT_PROPERTIES_3 {
                let more = place.cast::<vk::FormatProperties3<'_>>();
                (*more).buffer_features |= vk::FormatFeatureFlags2::VERTEX_BUFFER;
            }
        });
    }
}

unsafe extern "system" fn extensions(
    device: vk::PhysicalDevice,
    layer: *const c_char,
    count: *mut u32,
    list: *mut vk::ExtensionProperties,
) -> vk::Result {
    let Some(get) = EXTENSIONS.get() else {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    };
    // SAFETY: the caller passes valid places, and room for `count` extensions if there is a list.
    unsafe {
        if !layer.is_null() {
            return get(device, layer, count, list);
        }
        let mut found = 0;
        let result = get(device, layer, &mut found, null_mut());
        if result != vk::Result::SUCCESS {
            return result;
        }
        let mut all = vec![vk::ExtensionProperties::default(); found as usize];
        let result = get(device, layer, &mut found, all.as_mut_ptr());
        if result != vk::Result::SUCCESS {
            return result;
        }
        all.truncate(found as usize);
        all.extend(ADDED);
        if list.is_null() {
            *count = all.len() as u32;
            return vk::Result::SUCCESS;
        }
        let room = all.len().min(*count as usize);
        std::ptr::copy_nonoverlapping(all.as_ptr(), list, room);
        *count = room as u32;
        if room < all.len() {
            return vk::Result::INCOMPLETE;
        }
        vk::Result::SUCCESS
    }
}

unsafe extern "system" fn create_device(
    physical: vk::PhysicalDevice,
    info: *const vk::DeviceCreateInfo<'_>,
    allocator: *const vk::AllocationCallbacks<'_>,
    device: *mut vk::Device,
) -> vk::Result {
    let Some(create) = CREATE_DEVICE.get() else {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    };
    // SAFETY: the caller passes a valid description, whose copy lives until the call is over.
    // MoltenVK must not see the extension or its feature. The render server made the list for this
    // call and does not look at it meanwhile, so the feature can be off until the call is over.
    unsafe {
        let mut info = *info;
        let mut names = Vec::new();
        for index in 0..info.enabled_extension_count as usize {
            let name = *info.pp_enabled_extension_names.add(index);
            let text = CStr::from_ptr(name);
            if text != vk::EXT_PROVOKING_VERTEX_NAME && text != vk::EXT_DEPTH_CLIP_ENABLE_NAME {
                names.push(name);
            }
        }
        info.enabled_extension_count = names.len() as u32;
        info.pp_enabled_extension_names = names.as_ptr();
        let mut hidden = Vec::new();
        each(info.p_next.cast_mut(), |place| {
            let feature = match (*place).s_type {
                vk::StructureType::PHYSICAL_DEVICE_PROVOKING_VERTEX_FEATURES_EXT => {
                    let vertex = place.cast::<vk::PhysicalDeviceProvokingVertexFeaturesEXT<'_>>();
                    &raw mut (*vertex).provoking_vertex_last
                }
                vk::StructureType::PHYSICAL_DEVICE_DEPTH_CLIP_ENABLE_FEATURES_EXT => {
                    let clip = place.cast::<vk::PhysicalDeviceDepthClipEnableFeaturesEXT<'_>>();
                    &raw mut (*clip).depth_clip_enable
                }
                _ => return,
            };
            hidden.push((feature, feature.replace(vk::FALSE)));
        });
        let result = create(physical, &info, allocator, device);
        for (feature, asked) in hidden {
            *feature = asked;
        }
        result
    }
}

unsafe extern "system" fn create_pipelines(
    device: vk::Device,
    cache: vk::PipelineCache,
    count: u32,
    infos: *const vk::GraphicsPipelineCreateInfo<'_>,
    allocator: *const vk::AllocationCallbacks<'_>,
    pipelines: *mut vk::Pipeline,
) -> vk::Result {
    let Some(create) = CREATE_PIPELINES.get() else {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    };
    // SAFETY: the caller passes `count` valid descriptions. The copies live until the call is over.
    unsafe {
        let mut infos = std::slice::from_raw_parts(infos, count as usize).to_vec();
        let states: Vec<_> = infos.iter().map(|info| State::new(info)).collect();
        for (info, state) in infos.iter_mut().zip(&states) {
            if let Some(rasterization) = &state.rasterization {
                info.p_rasterization_state = rasterization;
            }
            if let Some(input) = &state.input {
                info.p_vertex_input_state = input;
            }
        }
        create(device, cache, count, infos.as_ptr(), allocator, pipelines)
    }
}

/// The parts of a pipeline that differ for MoltenVK.
struct State<'a> {
    rasterization: Option<vk::PipelineRasterizationStateCreateInfo<'a>>,
    input: Option<vk::PipelineVertexInputStateCreateInfo<'a>>,
    /// What `input` points to.
    _attributes: Vec<vk::VertexInputAttributeDescription>,
}

impl<'a> State<'a> {
    /// # Safety
    ///
    /// `info` has to be a valid description.
    unsafe fn new(info: &vk::GraphicsPipelineCreateInfo<'a>) -> Self {
        let mut attributes = Vec::new();
        let mut input = None;
        // SAFETY: the caller promises it.
        unsafe {
            if let Some(&original) = info.p_vertex_input_state.as_ref()
                && original.vertex_attribute_description_count > 0
            {
                attributes = std::slice::from_raw_parts(
                    original.p_vertex_attribute_descriptions,
                    original.vertex_attribute_description_count as usize,
                )
                .to_vec();
                let mut is_changed = false;
                for attribute in &mut attributes {
                    if let Some(format) = substitute(attribute.format) {
                        attribute.format = format;
                        is_changed = true;
                    }
                }
                input = is_changed.then_some(vk::PipelineVertexInputStateCreateInfo {
                    p_vertex_attribute_descriptions: attributes.as_ptr(),
                    ..original
                });
            }
            Self {
                rasterization: info
                    .p_rasterization_state
                    .as_ref()
                    .map(|state| with_depth(*state)),
                input,
                _attributes: attributes,
            }
        }
    }
}

/// Says in the words of Vulkan 1.0 what happens outside of the depth range.
///
/// # Safety
///
/// `state` has to come with a valid list.
unsafe fn with_depth(
    mut state: vk::PipelineRasterizationStateCreateInfo<'_>,
) -> vk::PipelineRasterizationStateCreateInfo<'_> {
    // SAFETY: the caller promises it.
    unsafe {
        each(state.p_next.cast_mut(), |place| {
            if (*place).s_type
                == vk::StructureType::PIPELINE_RASTERIZATION_DEPTH_CLIP_STATE_CREATE_INFO_EXT
            {
                let clip = place.cast::<vk::PipelineRasterizationDepthClipStateCreateInfoEXT<'_>>();
                state.depth_clamp_enable = u32::from((*clip).depth_clip_enable == vk::FALSE);
            }
        });
    }
    state
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn has_a_substitute_only_for_what_metal_lacks() {
        for format in [
            vk::Format::A2B10G10R10_UNORM_PACK32,
            vk::Format::A2B10G10R10_SNORM_PACK32,
            vk::Format::R32G32B32_SFLOAT,
        ] {
            assert!(substitute(format).is_none());
        }
        for format in [
            vk::Format::A2R10G10B10_UNORM_PACK32,
            vk::Format::A2R10G10B10_SNORM_PACK32,
            vk::Format::A2B10G10R10_USCALED_PACK32,
        ] {
            let other = substitute(format).unwrap();
            assert!(substitute(other).is_none());
        }
    }

    #[test]
    fn clamps_where_nothing_is_cut_off() {
        for (clips, clamps) in [(vk::TRUE, vk::FALSE), (vk::FALSE, vk::TRUE)] {
            let mut clip = vk::PipelineRasterizationDepthClipStateCreateInfoEXT::default()
                .depth_clip_enable(clips == vk::TRUE);
            let state = vk::PipelineRasterizationStateCreateInfo::default().push_next(&mut clip);
            // SAFETY: the list has one valid part.
            let state = unsafe { with_depth(state) };
            assert_eq!(state.depth_clamp_enable, clamps);
        }
        let state = vk::PipelineRasterizationStateCreateInfo::default().depth_clamp_enable(true);
        // SAFETY: the list is empty.
        let state = unsafe { with_depth(state) };
        assert_eq!(state.depth_clamp_enable, vk::TRUE);
    }
}
