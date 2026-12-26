//! Linux DMA-BUF accelerated OSR capture backend (Vulkan external memory + 3-slot ring).

#![cfg(target_os = "linux")]

use super::{
    decode_sentinel_pixel, finalize_capture_slot, pack_bgra_to_shm, pack_nv12_to_shm,
    pack_rgba_to_shm, parse_env_strict, parse_env_truthy, select_gpu_adapter_index,
    AcceleratedCaptureBackend, CaptureConfig, CaptureRing, GpuAdapterCandidate, PendingGpuFrame,
    CAPTURE_RING_DEPTH,
};
use crate::shm::WorkerShm;
use ash::vk;
use cef_rs_core::{AlphaMode, ErrorCode, PixelFormat, RenderResult, StructuredError};
use std::ffi::{CStr, CString};
use std::path::Path;
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

pub const NV12_SHADER_SPV: &[u8] = include_bytes!("shaders/nv12_convert.comp.spv");
const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

fn unsupported(msg: impl Into<String>) -> StructuredError {
    let msg = msg.into();
    StructuredError::new(
        ErrorCode::InternalError,
        format!("LinuxDmaBuf capture unsupported: {msg}"),
        "Use --capture-mode auto or cpu to fall back to CpuOnPaint.",
        false,
    )
}

fn vk_err(context: &str, err: impl std::fmt::Display) -> StructuredError {
    StructuredError::new(
        ErrorCode::InternalError,
        format!("LinuxDmaBuf Vulkan {context} failed: {err}"),
        "Update Mesa/Vulkan drivers or use --capture-mode cpu.",
        false,
    )
}

/// Duplicates a CEF DMA-BUF plane fd with explicit ownership handoff semantics: Vulkan closes
/// the returned fd on successful VkImportMemoryFdInfoKHR allocation; caller closes it only on
/// pre-ownership failure.
pub fn import_fd_with_cleanup<F>(plane_fd: i32, allocate: F) -> RenderResult<i32>
where
    F: FnOnce(i32) -> bool,
{
    if plane_fd < 0 {
        return Err(StructuredError::new(
            ErrorCode::InternalError,
            "LinuxDmaBuf: invalid DMA-BUF plane fd.",
            "Use --capture-mode auto/cpu.",
            false,
        ));
    }
    let dup = unsafe { libc::dup(plane_fd) };
    if dup < 0 {
        return Err(StructuredError::new(
            ErrorCode::InternalError,
            format!(
                "libc::dup(plane.fd={plane_fd}) failed: {}",
                std::io::Error::last_os_error()
            ),
            "Raise the process fd limit or fall back to CpuOnPaint.",
            true,
        ));
    }
    if !allocate(dup) {
        unsafe { libc::close(dup) };
        return Err(StructuredError::new(
            ErrorCode::InternalError,
            "LinuxDmaBuf: VkAllocateMemory failed before taking fd ownership.",
            "Fall back to CpuOnPaint.",
            false,
        ));
    }
    Ok(dup)
}

struct StagingBuffer {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    ptr: *mut u8,
    size: usize,
    non_coherent: bool,
}

struct Slot {
    sentinel: StagingBuffer,
    payload: StagingBuffer,
    fence: vk::Fence,
    cmd: vk::CommandBuffer,
    descriptor: vk::DescriptorSet,
}

struct TransientImage {
    view: vk::ImageView,
    image: vk::Image,
    memories: Vec<vk::DeviceMemory>,
}

unsafe fn destroy_transient_image(device: &ash::Device, transient: TransientImage) {
    if transient.view != vk::ImageView::null() {
        device.destroy_image_view(transient.view, None);
    }
    if transient.image != vk::Image::null() {
        device.destroy_image(transient.image, None);
    }
    for memory in transient.memories {
        if memory != vk::DeviceMemory::null() {
            device.free_memory(memory, None);
        }
    }
}

unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

struct Shared {
    _entry: ash::Entry,
    instance: ash::Instance,
    physical: vk::PhysicalDevice,
    device: ash::Device,
    queue_family: u32,
    queue: vk::Queue,
    command_pool: vk::CommandPool,
    descriptor_set_layout: vk::DescriptorSetLayout,
    descriptor_pool: vk::DescriptorPool,
    pipeline_layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    sampler: vk::Sampler,
    slots: Vec<Slot>,
}

struct ActivePaint {
    tab_id: usize,
    frame: u32,
    shm_slot: usize,
    expected_token: u32,
    shm: Option<Arc<WorkerShm>>,
    config: CaptureConfig,
    on_ready: Option<Arc<dyn Fn(PendingGpuFrame) + Send + Sync>>,
    on_stale: Option<Arc<dyn Fn(PendingGpuFrame) + Send + Sync>>,
}

struct ReadbackRequest {
    staging_slot: usize,
    pending: PendingGpuFrame,
    expected_token: u32,
    shm: Option<Arc<WorkerShm>>,
    config: CaptureConfig,
    format: PixelFormat,
    transient: TransientImage,
    on_ready: Option<Arc<dyn Fn(PendingGpuFrame) + Send + Sync>>,
    on_stale: Option<Arc<dyn Fn(PendingGpuFrame) + Send + Sync>>,
}

enum ReadbackJob {
    Process(ReadbackRequest),
}

pub struct LinuxDmaBufCaptureBackend {
    shared: Arc<Shared>,
    ring: Arc<Mutex<CaptureRing>>,
    job_tx: mpsc::Sender<ReadbackJob>,
    pub width: u32,
    pub height: u32,
    pub pixel_format: PixelFormat,
    drm_render_node: Option<String>,
    active: Option<ActivePaint>,
}

/// Resolves a `/dev/dri/renderD*` path matching `(render_major, render_minor)` from
/// `VK_EXT_physical_device_drm`, so Vulkan device selection aligns with Chromium's
/// `--render-node-override`.
fn resolve_drm_render_node(dev_dri: &Path, major: i64, minor: i64) -> Option<String> {
    let entries = std::fs::read_dir(dev_dri).ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with("renderD") {
            continue;
        }
        let path = entry.path();
        let Ok(cpath) = CString::new(path.to_string_lossy().as_bytes()) else {
            continue;
        };
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::stat(cpath.as_ptr(), &mut st) } == 0 {
            let dev_major = libc::major(st.st_rdev) as i64;
            let dev_minor = libc::minor(st.st_rdev) as i64;
            if dev_major == major && dev_minor == minor {
                return Some(path.to_string_lossy().into_owned());
            }
        }
    }
    None
}

/// Required Vulkan 1.1 device extensions for DMA-BUF import with explicit DRM modifiers.
/// `VK_KHR_image_format_list` is a spec-mandated dependency of `VK_EXT_image_drm_format_modifier`
/// on Vulkan 1.1 devices (promoted to core only in Vulkan 1.2).
pub(crate) fn required_extensions() -> [&'static CStr; 4] {
    [
        c"VK_KHR_external_memory_fd",
        c"VK_EXT_external_memory_dma_buf",
        c"VK_KHR_image_format_list",
        c"VK_EXT_image_drm_format_modifier",
    ]
}

/// Decodes little-endian SPIR-V bytes into a 4-byte-aligned `Vec<u32>` so `ShaderModuleCreateInfo`
/// never casts an unaligned `&[u8]` pointer to `*const u32` (critical on ARM64).
pub(crate) fn decode_spirv_words(bytes: &[u8]) -> RenderResult<Vec<u32>> {
    if bytes.len() < 20 || !bytes.len().is_multiple_of(4) {
        return Err(vk_err(
            "decode_spirv_words",
            format!("invalid SPIR-V byte length {}", bytes.len()),
        ));
    }
    let words: Vec<u32> = bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|chunk| u32::from_le_bytes(*chunk))
        .collect();
    if words[0] != 0x0723_0203 {
        return Err(vk_err(
            "decode_spirv_words",
            format!("invalid SPIR-V magic 0x{:08x}", words[0]),
        ));
    }
    Ok(words)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DmaBufPlaneSpec {
    pub stride: u32,
    pub offset: u64,
    pub fd: i32,
}

/// Validates CEF DMA-BUF plane metadata and constructs `VkSubresourceLayout` entries for
/// `VkImageDrmFormatModifierExplicitCreateInfoEXT`. Sets `size = 0` per
/// `VUID-VkImageDrmFormatModifierExplicitCreateInfoEXT-size-02267`.
pub(crate) fn build_dmabuf_plane_layouts(
    planes: &[DmaBufPlaneSpec],
    width: u32,
    modifier: u64,
) -> RenderResult<Vec<vk::SubresourceLayout>> {
    if planes.is_empty() || planes.len() > 4 {
        return Err(unsupported(format!("invalid plane_count={}", planes.len())));
    }
    if modifier == DRM_FORMAT_MOD_INVALID {
        return Err(unsupported("DRM_FORMAT_MOD_INVALID modifier"));
    }
    let min_primary_stride = width.saturating_mul(4);
    if planes[0].fd < 0 || planes[0].stride < min_primary_stride {
        return Err(unsupported(format!(
            "invalid primary plane fd={} stride={} (need >= {min_primary_stride})",
            planes[0].fd, planes[0].stride
        )));
    }
    let mut layouts = Vec::with_capacity(planes.len());
    for (idx, plane) in planes.iter().enumerate() {
        if plane.fd < 0 {
            return Err(unsupported(format!(
                "invalid DMA-BUF plane[{idx}].fd={}",
                plane.fd
            )));
        }
        layouts.push(vk::SubresourceLayout {
            offset: plane.offset,
            size: 0,
            row_pitch: plane.stride as u64,
            array_pitch: 0,
            depth_pitch: 0,
        });
    }
    Ok(layouts)
}

fn memory_plane_aspect(plane_idx: usize) -> Option<vk::ImageAspectFlags> {
    match plane_idx {
        0 => Some(vk::ImageAspectFlags::MEMORY_PLANE_0_EXT),
        1 => Some(vk::ImageAspectFlags::MEMORY_PLANE_1_EXT),
        2 => Some(vk::ImageAspectFlags::MEMORY_PLANE_2_EXT),
        3 => Some(vk::ImageAspectFlags::MEMORY_PLANE_3_EXT),
        _ => None,
    }
}

fn fd_inode_key(fd: i32) -> Option<(libc::dev_t, libc::ino_t)> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } == 0 {
        Some((st.st_dev, st.st_ino))
    } else {
        None
    }
}

/// Returns true when multi-plane DMA-BUF planes reference distinct kernel buffer objects and
/// therefore require `VK_IMAGE_CREATE_DISJOINT_BIT` + per-plane `vkBindImageMemory2`.
pub(crate) fn dmabuf_planes_are_disjoint(planes: &[DmaBufPlaneSpec]) -> bool {
    if planes.len() <= 1 {
        return false;
    }
    let first_fd = planes[0].fd;
    let first_key = fd_inode_key(first_fd);
    planes[1..].iter().any(|plane| {
        if plane.fd == first_fd {
            return false;
        }
        match (first_key, fd_inode_key(plane.fd)) {
            (Some(a), Some(b)) => a != b,
            _ => true,
        }
    })
}

impl LinuxDmaBufCaptureBackend {
    /// Returns the `/dev/dri/renderD*` node bound to the selected Vulkan physical device (when
    /// reported via `VK_EXT_physical_device_drm` or configured via `CEF_RS_DRM_NODE`), used to
    /// pass `--render-node-override` to Chromium on multi-GPU Linux systems.
    pub fn drm_render_node(&self) -> Option<&str> {
        self.drm_render_node.as_deref()
    }

    pub fn new(
        width: u32,
        height: u32,
        pixel_format: PixelFormat,
        _fps: u32,
    ) -> RenderResult<Self> {
        let nv12_width_ok = pixel_format != PixelFormat::Nv12 || width.is_multiple_of(4);
        if width == 0 || height == 0 || !nv12_width_ok || !height.is_multiple_of(2) {
            return Err(unsupported(format!(
                "DMA-BUF capture requires even dimensions (and width divisible by 4 for NV12), got {width}x{height} ({pixel_format:?})"
            )));
        }
        let dev_dri = Path::new("/dev/dri");
        if !dev_dri.is_dir() {
            return Err(unsupported(
                "/dev/dri GPU nodes are not present on this host",
            ));
        }
        let entry = unsafe { ash::Entry::load() }
            .map_err(|e| unsupported(format!("libvulkan.so.1 could not be loaded: {e}")))?;
        let app_name = CString::new("cef-rs-worker").unwrap();
        let app_info = vk::ApplicationInfo {
            p_application_name: app_name.as_ptr(),
            application_version: vk::make_api_version(0, 0, 3, 0),
            api_version: vk::API_VERSION_1_1,
            ..Default::default()
        };
        let validation_env = std::env::var("CEF_RS_VK_VALIDATION").ok();
        let want_validation = parse_env_truthy(validation_env.as_deref());
        let strict_validation = parse_env_strict(validation_env.as_deref());
        let validation_layer = c"VK_LAYER_KHRONOS_validation";
        let mut enabled_layers: Vec<*const std::os::raw::c_char> = Vec::new();
        if want_validation {
            let has_validation = unsafe { entry.enumerate_instance_layer_properties() }
                .unwrap_or_default()
                .iter()
                .any(|layer| {
                    let name = unsafe { CStr::from_ptr(layer.layer_name.as_ptr()) };
                    name == validation_layer
                });
            if has_validation {
                enabled_layers.push(validation_layer.as_ptr());
            } else if strict_validation {
                return Err(unsupported(
                    "CEF_RS_VK_VALIDATION=strict requested, but VK_LAYER_KHRONOS_validation is not installed",
                ));
            } else {
                eprintln!(
                    "[cef-rs-worker] LinuxDmaBuf: CEF_RS_VK_VALIDATION requested, but VK_LAYER_KHRONOS_validation is not installed; continuing without validation layer"
                );
            }
        }
        let instance_info = vk::InstanceCreateInfo {
            p_application_info: &app_info,
            enabled_layer_count: enabled_layers.len() as u32,
            pp_enabled_layer_names: if enabled_layers.is_empty() {
                std::ptr::null()
            } else {
                enabled_layers.as_ptr()
            },
            ..Default::default()
        };
        let instance = unsafe { entry.create_instance(&instance_info, None) }
            .map_err(|e| unsupported(format!("vkCreateInstance failed: {e}")))?;
        let physicals = unsafe { instance.enumerate_physical_devices() }
            .map_err(|e| vk_err("enumerate_physical_devices", e))?;
        let required = required_extensions();
        let drm_props_ext = c"VK_EXT_physical_device_drm";
        let mut eligible: Vec<(vk::PhysicalDevice, u32, Option<String>)> = Vec::new();
        let mut candidates: Vec<GpuAdapterCandidate> = Vec::new();
        for physical in physicals {
            let exts = unsafe { instance.enumerate_device_extension_properties(physical) }
                .unwrap_or_default();
            let has_ext = |wanted: &CStr| {
                exts.iter().any(|e| {
                    let name = unsafe { CStr::from_ptr(e.extension_name.as_ptr()) };
                    name == wanted
                })
            };
            if !required.iter().all(|req| has_ext(req)) {
                continue;
            }
            let families =
                unsafe { instance.get_physical_device_queue_family_properties(physical) };
            let Some((idx, _)) = families.iter().enumerate().find(|(_, props)| {
                props
                    .queue_flags
                    .contains(vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE)
            }) else {
                continue;
            };
            let props = unsafe { instance.get_physical_device_properties(physical) };
            let name = unsafe { CStr::from_ptr(props.device_name.as_ptr()) }
                .to_string_lossy()
                .into_owned();
            let is_software = props.device_type == vk::PhysicalDeviceType::CPU;
            let is_discrete = props.device_type == vk::PhysicalDeviceType::DISCRETE_GPU;
            let drm_node = if has_ext(drm_props_ext) {
                let mut drm_props = vk::PhysicalDeviceDrmPropertiesEXT::default();
                let mut props2 = vk::PhysicalDeviceProperties2 {
                    p_next: (&mut drm_props as *mut vk::PhysicalDeviceDrmPropertiesEXT)
                        .cast::<std::ffi::c_void>(),
                    ..Default::default()
                };
                unsafe { instance.get_physical_device_properties2(physical, &mut props2) };
                if drm_props.has_render != 0 {
                    resolve_drm_render_node(dev_dri, drm_props.render_major, drm_props.render_minor)
                } else {
                    None
                }
            } else {
                None
            };
            candidates.push(GpuAdapterCandidate {
                name,
                vendor_id: props.vendor_id,
                is_discrete,
                is_software,
                luid: None,
                drm_node: drm_node.clone(),
            });
            eligible.push((physical, idx as u32, drm_node));
        }
        let selector = std::env::var("CEF_RS_DRM_NODE")
            .ok()
            .or_else(|| std::env::var("CEF_RS_GPU_ADAPTER").ok());
        let chosen_idx = select_gpu_adapter_index(&candidates, selector.as_deref(), true);
        let (physical, queue_family, drm_render_node) = match chosen_idx {
            Some(idx) => eligible.swap_remove(idx),
            None => {
                unsafe { instance.destroy_instance(None) };
                return Err(unsupported(
                    "no hardware GPU supports VK_KHR_external_memory_fd + DMA-BUF + DRM format modifier (or matched CEF_RS_DRM_NODE/CEF_RS_GPU_ADAPTER)",
                ));
            }
        };
        let priorities = [1.0f32];
        let queue_infos = [vk::DeviceQueueCreateInfo {
            queue_family_index: queue_family,
            queue_count: 1,
            p_queue_priorities: priorities.as_ptr(),
            ..Default::default()
        }];
        let ext_ptrs: Vec<*const std::os::raw::c_char> =
            required.iter().map(|c| c.as_ptr()).collect();
        let device_info = vk::DeviceCreateInfo {
            queue_create_info_count: 1,
            p_queue_create_infos: queue_infos.as_ptr(),
            enabled_extension_count: ext_ptrs.len() as u32,
            pp_enabled_extension_names: ext_ptrs.as_ptr(),
            ..Default::default()
        };
        let device =
            unsafe { instance.create_device(physical, &device_info, None) }.map_err(|e| {
                unsafe { instance.destroy_instance(None) };
                vk_err("vkCreateDevice", e)
            })?;
        let queue = unsafe { device.get_device_queue(queue_family, 0) };
        let pool_info = vk::CommandPoolCreateInfo {
            queue_family_index: queue_family,
            flags: vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER,
            ..Default::default()
        };
        let command_pool = unsafe { device.create_command_pool(&pool_info, None) }
            .map_err(|e| vk_err("create_command_pool", e))?;

        // Descriptor set layout: binding 0 combined image sampler, binding 1 storage buffer.
        let bindings = [
            vk::DescriptorSetLayoutBinding {
                binding: 0,
                descriptor_type: vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
                descriptor_count: 1,
                stage_flags: vk::ShaderStageFlags::COMPUTE,
                ..Default::default()
            },
            vk::DescriptorSetLayoutBinding {
                binding: 1,
                descriptor_type: vk::DescriptorType::STORAGE_BUFFER,
                descriptor_count: 1,
                stage_flags: vk::ShaderStageFlags::COMPUTE,
                ..Default::default()
            },
        ];
        let set_layout_info = vk::DescriptorSetLayoutCreateInfo {
            binding_count: bindings.len() as u32,
            p_bindings: bindings.as_ptr(),
            ..Default::default()
        };
        let set_layout = unsafe { device.create_descriptor_set_layout(&set_layout_info, None) }
            .map_err(|e| vk_err("create_descriptor_set_layout", e))?;
        let push_range = [vk::PushConstantRange {
            stage_flags: vk::ShaderStageFlags::COMPUTE,
            offset: 0,
            size: 8,
        }];
        let pipeline_layout_info = vk::PipelineLayoutCreateInfo {
            set_layout_count: 1,
            p_set_layouts: &set_layout,
            push_constant_range_count: push_range.len() as u32,
            p_push_constant_ranges: push_range.as_ptr(),
            ..Default::default()
        };
        let pipeline_layout = unsafe { device.create_pipeline_layout(&pipeline_layout_info, None) }
            .map_err(|e| vk_err("create_pipeline_layout", e))?;
        let spirv_words = decode_spirv_words(NV12_SHADER_SPV)?;
        let shader_info = vk::ShaderModuleCreateInfo {
            code_size: spirv_words.len() * std::mem::size_of::<u32>(),
            p_code: spirv_words.as_ptr(),
            ..Default::default()
        };
        let shader = unsafe { device.create_shader_module(&shader_info, None) }
            .map_err(|e| vk_err("create_shader_module", e))?;
        let stage = vk::PipelineShaderStageCreateInfo {
            stage: vk::ShaderStageFlags::COMPUTE,
            module: shader,
            p_name: c"main".as_ptr(),
            ..Default::default()
        };
        let compute_info = vk::ComputePipelineCreateInfo {
            stage,
            layout: pipeline_layout,
            ..Default::default()
        };
        let pipelines = unsafe {
            device.create_compute_pipelines(vk::PipelineCache::null(), &[compute_info], None)
        }
        .map_err(|(_, e)| vk_err("create_compute_pipelines", e))?;
        let pipeline = pipelines[0];
        // Keep `set_layout` alive until `Shared::drop` because `allocate_descriptor_sets` below
        // references it; destroying it here caused a Vulkan use-after-destroy.
        unsafe {
            device.destroy_shader_module(shader, None);
        }

        let sampler_info = vk::SamplerCreateInfo {
            mag_filter: vk::Filter::NEAREST,
            min_filter: vk::Filter::NEAREST,
            address_mode_u: vk::SamplerAddressMode::CLAMP_TO_EDGE,
            address_mode_v: vk::SamplerAddressMode::CLAMP_TO_EDGE,
            address_mode_w: vk::SamplerAddressMode::CLAMP_TO_EDGE,
            ..Default::default()
        };
        let sampler = unsafe { device.create_sampler(&sampler_info, None) }
            .map_err(|e| vk_err("create_sampler", e))?;

        let payload_size = if pixel_format == PixelFormat::Nv12 {
            (width as usize) * (height as usize) * 3 / 2
        } else {
            (width as usize) * (height as usize) * 4
        };
        let mut slots = Vec::with_capacity(CAPTURE_RING_DEPTH);
        for _ in 0..CAPTURE_RING_DEPTH {
            let sentinel = create_staging_buffer(&device, &instance, physical, 4)?;
            let payload = create_staging_buffer(&device, &instance, physical, payload_size)?;
            let fence = unsafe { device.create_fence(&vk::FenceCreateInfo::default(), None) }
                .map_err(|e| vk_err("create_fence", e))?;
            let cmd = unsafe {
                device.allocate_command_buffers(&vk::CommandBufferAllocateInfo {
                    command_pool,
                    level: vk::CommandBufferLevel::PRIMARY,
                    command_buffer_count: 1,
                    ..Default::default()
                })
            }
            .map_err(|e| vk_err("allocate_command_buffers", e))?[0];
            slots.push(Slot {
                sentinel,
                payload,
                fence,
                cmd,
                descriptor: vk::DescriptorSet::null(),
            });
        }
        // Descriptor pool + per-slot descriptor sets.
        let pool_sizes = [
            vk::DescriptorPoolSize {
                ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
                descriptor_count: CAPTURE_RING_DEPTH as u32,
            },
            vk::DescriptorPoolSize {
                ty: vk::DescriptorType::STORAGE_BUFFER,
                descriptor_count: CAPTURE_RING_DEPTH as u32,
            },
        ];
        let descriptor_pool = unsafe {
            device.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo {
                    max_sets: CAPTURE_RING_DEPTH as u32,
                    pool_size_count: pool_sizes.len() as u32,
                    p_pool_sizes: pool_sizes.as_ptr(),
                    ..Default::default()
                },
                None,
            )
        }
        .map_err(|e| vk_err("create_descriptor_pool", e))?;
        let layouts = [set_layout; CAPTURE_RING_DEPTH];
        let sets = unsafe {
            device.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo {
                descriptor_pool,
                descriptor_set_count: layouts.len() as u32,
                p_set_layouts: layouts.as_ptr(),
                ..Default::default()
            })
        }
        .map_err(|e| vk_err("allocate_descriptor_sets", e))?;
        for (slot, set) in slots.iter_mut().zip(sets) {
            slot.descriptor = set;
        }

        let shared = Arc::new(Shared {
            _entry: entry,
            instance,
            physical,
            device,
            queue_family,
            queue,
            command_pool,
            descriptor_set_layout: set_layout,
            descriptor_pool,
            pipeline_layout,
            pipeline,
            sampler,
            slots,
        });
        let ring = Arc::new(Mutex::new(CaptureRing::new()));
        let stale_discards = Arc::new(Mutex::new(0u64));
        let (job_tx, job_rx) = mpsc::channel::<ReadbackJob>();
        let readback_shared = Arc::clone(&shared);
        let readback_ring = Arc::clone(&ring);
        let readback_stale = Arc::clone(&stale_discards);
        let transparent = pixel_format == PixelFormat::Bgra8;
        std::thread::Builder::new()
            .name("cef-linux-dmabuf-readback".to_string())
            .spawn(move || {
                while let Ok(ReadbackJob::Process(req)) = job_rx.recv() {
                    process_readback(
                        &readback_shared,
                        &readback_ring,
                        &readback_stale,
                        req,
                        transparent,
                    );
                }
            })
            .map_err(|e| vk_err("spawn readback thread", e))?;

        Ok(Self {
            shared,
            ring,
            job_tx,
            width,
            height,
            pixel_format,
            drm_render_node,
            active: None,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn begin_accelerated_frame(
        &mut self,
        tab_id: usize,
        frame: u32,
        shm_slot: usize,
        expected_token: u32,
        shm: Option<Arc<WorkerShm>>,
        config: CaptureConfig,
        on_ready: Option<Arc<dyn Fn(PendingGpuFrame) + Send + Sync>>,
        on_stale: Option<Arc<dyn Fn(PendingGpuFrame) + Send + Sync>>,
    ) {
        self.active = Some(ActivePaint {
            tab_id,
            frame,
            shm_slot,
            expected_token,
            shm,
            config,
            on_ready,
            on_stale,
        });
    }

    /// CEF accelerated paint entry point. Must be called on the UI thread; never maps payload.
    pub fn submit_accelerated_paint(
        &mut self,
        info: &cef::AcceleratedPaintInfo,
    ) -> RenderResult<PendingGpuFrame> {
        if info.plane_count <= 0 || info.plane_count > 4 {
            return Err(unsupported(format!(
                "invalid plane_count={}",
                info.plane_count
            )));
        }
        let plane_count = info.plane_count as usize;
        let planes: Vec<DmaBufPlaneSpec> = info.planes[..plane_count]
            .iter()
            .map(|p| DmaBufPlaneSpec {
                stride: p.stride,
                offset: p.offset,
                fd: p.fd,
            })
            .collect();
        let plane_layouts = build_dmabuf_plane_layouts(&planes, self.width, info.modifier)?;
        let active = self.active.take().unwrap_or(ActivePaint {
            tab_id: 0,
            frame: 0,
            shm_slot: 0,
            expected_token: super::frame_sentinel_token_for(0),
            shm: None,
            config: CaptureConfig::default(),
            on_ready: None,
            on_stale: None,
        });
        let slot_idx = {
            let mut ring = self.ring.lock().unwrap();
            let deadline = Instant::now() + Duration::from_millis(50);
            loop {
                if let Some(slot) = ring.acquire() {
                    break slot;
                }
                if Instant::now() >= deadline {
                    return Err(StructuredError::new(
                        ErrorCode::InternalError,
                        "LinuxDmaBuf: all 3 staging ring slots are busy.",
                        "Reduce workers or stalled GPU reads.",
                        true,
                    ));
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        let cef_format = match info.format {
            cef::ColorType::RGBA_8888 => PixelFormat::Rgba8,
            _ => PixelFormat::Bgra8,
        };
        let transient =
            match self.import_and_record(&active, slot_idx, info, &planes, &plane_layouts) {
                Ok(t) => t,
                Err(err) => {
                    self.ring.lock().unwrap().release(slot_idx);
                    return Err(err);
                }
            };
        let pending = PendingGpuFrame::new(
            active.tab_id,
            active.frame,
            active.shm_slot,
            self.width,
            self.height,
        );
        if let Err(mpsc::SendError(ReadbackJob::Process(req))) =
            self.job_tx.send(ReadbackJob::Process(ReadbackRequest {
                staging_slot: slot_idx,
                pending,
                expected_token: active.expected_token,
                shm: active.shm,
                config: active.config,
                format: cef_format,
                transient,
                on_ready: active.on_ready,
                on_stale: active.on_stale,
            }))
        {
            unsafe { destroy_transient_image(&self.shared.device, req.transient) };
            self.ring.lock().unwrap().release(slot_idx);
            return Err(StructuredError::new(
                ErrorCode::InternalError,
                "LinuxDmaBuf readback thread disconnected.",
                "Retry the render.",
                true,
            ));
        }
        Ok(pending)
    }

    fn import_and_record(
        &mut self,
        active: &ActivePaint,
        slot_idx: usize,
        info: &cef::AcceleratedPaintInfo,
        planes: &[DmaBufPlaneSpec],
        plane_layouts: &[vk::SubresourceLayout],
    ) -> RenderResult<TransientImage> {
        let shared = &self.shared;
        let format = match info.format {
            cef::ColorType::RGBA_8888 => vk::Format::R8G8B8A8_UNORM,
            _ => vk::Format::B8G8R8A8_UNORM,
        };
        let extent = vk::Extent3D {
            width: self.width,
            height: self.height + 2,
            depth: 1,
        };
        let disjoint = dmabuf_planes_are_disjoint(planes);
        let create_flags = if disjoint {
            vk::ImageCreateFlags::DISJOINT
        } else {
            vk::ImageCreateFlags::empty()
        };
        let mut drm_info = vk::ImageDrmFormatModifierExplicitCreateInfoEXT {
            drm_format_modifier: info.modifier,
            drm_format_modifier_plane_count: plane_layouts.len() as u32,
            p_plane_layouts: plane_layouts.as_ptr(),
            ..Default::default()
        };
        let mut ext_info = vk::ExternalMemoryImageCreateInfo {
            handle_types: vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
            ..Default::default()
        };
        ext_info.p_next = &mut drm_info as *mut _ as *mut std::ffi::c_void;
        let image_info = vk::ImageCreateInfo {
            p_next: &ext_info as *const _ as *const std::ffi::c_void,
            flags: create_flags,
            image_type: vk::ImageType::TYPE_2D,
            format,
            extent,
            mip_levels: 1,
            array_layers: 1,
            samples: vk::SampleCountFlags::TYPE_1,
            tiling: vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT,
            usage: vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_SRC,
            sharing_mode: vk::SharingMode::EXCLUSIVE,
            initial_layout: vk::ImageLayout::UNDEFINED,
            ..Default::default()
        };
        let image = unsafe { shared.device.create_image(&image_info, None) }
            .map_err(|e| vk_err("create_image(dmabuf)", e))?;
        let mut memories: Vec<vk::DeviceMemory> =
            Vec::with_capacity(if disjoint { planes.len() } else { 1 });
        let bind_res: RenderResult<()> = if !disjoint {
            let reqs = unsafe { shared.device.get_image_memory_requirements(image) };
            let memory_type = find_memory_type(
                &shared.instance,
                shared.physical,
                reqs.memory_type_bits,
                vk::MemoryPropertyFlags::DEVICE_LOCAL,
            )
            .ok_or_else(|| unsupported("no DEVICE_LOCAL memory type for imported DMA-BUF image"));
            match memory_type.and_then(|mt| {
                allocate_imported_memory(shared, image, reqs, mt, planes[0].fd, true)
            }) {
                Ok(memory) => {
                    memories.push(memory);
                    unsafe { shared.device.bind_image_memory(image, memory, 0) }
                        .map_err(|e| vk_err("bind_image_memory", e))
                }
                Err(err) => Err(err),
            }
        } else {
            (|| -> RenderResult<()> {
                let mut plane_binds: Vec<vk::BindImagePlaneMemoryInfo> =
                    Vec::with_capacity(planes.len());
                for (idx, plane) in planes.iter().enumerate() {
                    let aspect = memory_plane_aspect(idx).ok_or_else(|| {
                        unsupported(format!("unsupported DMA-BUF plane index {idx}"))
                    })?;
                    let mut plane_req_info = vk::ImagePlaneMemoryRequirementsInfo {
                        plane_aspect: aspect,
                        ..Default::default()
                    };
                    let req_info = vk::ImageMemoryRequirementsInfo2 {
                        p_next: &mut plane_req_info as *mut _ as *mut std::ffi::c_void,
                        image,
                        ..Default::default()
                    };
                    let mut reqs2 = vk::MemoryRequirements2::default();
                    unsafe {
                        shared
                            .device
                            .get_image_memory_requirements2(&req_info, &mut reqs2);
                    }
                    let reqs = reqs2.memory_requirements;
                    let memory_type = find_memory_type(
                        &shared.instance,
                        shared.physical,
                        reqs.memory_type_bits,
                        vk::MemoryPropertyFlags::DEVICE_LOCAL,
                    )
                    .ok_or_else(|| {
                        unsupported(format!(
                            "no DEVICE_LOCAL memory type for disjoint DMA-BUF plane {idx}"
                        ))
                    })?;
                    let memory = allocate_imported_memory(
                        shared,
                        image,
                        reqs,
                        memory_type,
                        plane.fd,
                        false,
                    )?;
                    memories.push(memory);
                    plane_binds.push(vk::BindImagePlaneMemoryInfo {
                        plane_aspect: aspect,
                        ..Default::default()
                    });
                }
                let mut bind_infos: Vec<vk::BindImageMemoryInfo> = Vec::with_capacity(planes.len());
                for (memory, plane_bind) in memories.iter().zip(plane_binds.iter_mut()) {
                    bind_infos.push(vk::BindImageMemoryInfo {
                        p_next: plane_bind as *mut _ as *mut std::ffi::c_void,
                        image,
                        memory: *memory,
                        memory_offset: 0,
                        ..Default::default()
                    });
                }
                unsafe { shared.device.bind_image_memory2(&bind_infos) }
                    .map_err(|e| vk_err("bind_image_memory2(disjoint)", e))
            })()
        };
        if let Err(err) = bind_res {
            unsafe {
                destroy_transient_image(
                    &shared.device,
                    TransientImage {
                        view: vk::ImageView::null(),
                        image,
                        memories,
                    },
                );
            }
            return Err(err);
        }
        let view_info = vk::ImageViewCreateInfo {
            image,
            view_type: vk::ImageViewType::TYPE_2D,
            format,
            subresource_range: vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            },
            ..Default::default()
        };
        let view = match unsafe { shared.device.create_image_view(&view_info, None) } {
            Ok(v) => v,
            Err(e) => {
                unsafe {
                    destroy_transient_image(
                        &shared.device,
                        TransientImage {
                            view: vk::ImageView::null(),
                            image,
                            memories,
                        },
                    );
                }
                return Err(vk_err("create_image_view", e));
            }
        };

        let transient = TransientImage {
            view,
            image,
            memories,
        };
        let record_and_submit = (|| -> RenderResult<()> {
            // Command buffer recording: acquire DMA-BUF from external queue into TRANSFER_SRC_OPTIMAL,
            // copy sentinel (and BGRA payload when transparent), then transition to
            // SHADER_READ_ONLY_OPTIMAL before NV12 compute dispatch.
            let slot = &shared.slots[slot_idx];
            unsafe {
                shared
                    .device
                    .reset_command_buffer(slot.cmd, vk::CommandBufferResetFlags::empty())
            }
            .map_err(|e| vk_err("reset_command_buffer", e))?;
            let cmd = slot.cmd;
            unsafe {
                shared
                    .device
                    .begin_command_buffer(cmd, &vk::CommandBufferBeginInfo::default())
            }
            .map_err(|e| vk_err("begin_command_buffer", e))?;
            let subresource_range = vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            };
            // Acquire external DMA-BUF content without discarding compressed metadata (e.g. DCC/CCS)
            // and place the image into TRANSFER_SRC_OPTIMAL for vkCmdCopyImageToBuffer.
            let acquire_barrier = vk::ImageMemoryBarrier {
                src_access_mask: vk::AccessFlags::empty(),
                dst_access_mask: vk::AccessFlags::TRANSFER_READ,
                old_layout: vk::ImageLayout::GENERAL,
                new_layout: vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                src_queue_family_index: vk::QUEUE_FAMILY_EXTERNAL,
                dst_queue_family_index: shared.queue_family,
                image,
                subresource_range,
                ..Default::default()
            };
            unsafe {
                shared.device.cmd_pipeline_barrier(
                    cmd,
                    vk::PipelineStageFlags::TOP_OF_PIPE,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &[acquire_barrier],
                );
                let sentinel_region = [vk::BufferImageCopy {
                    buffer_offset: 0,
                    buffer_row_length: 0,
                    buffer_image_height: 0,
                    image_subresource: vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    },
                    image_offset: vk::Offset3D {
                        x: 1,
                        y: self.height as i32,
                        z: 0,
                    },
                    image_extent: vk::Extent3D {
                        width: 1,
                        height: 1,
                        depth: 1,
                    },
                }];
                shared.device.cmd_copy_image_to_buffer(
                    cmd,
                    image,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    slot.sentinel.buffer,
                    &sentinel_region,
                );
                if self.pixel_format == PixelFormat::Nv12 {
                    let to_shader_barrier = vk::ImageMemoryBarrier {
                        src_access_mask: vk::AccessFlags::TRANSFER_READ,
                        dst_access_mask: vk::AccessFlags::SHADER_READ,
                        old_layout: vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                        new_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                        src_queue_family_index: vk::QUEUE_FAMILY_IGNORED,
                        dst_queue_family_index: vk::QUEUE_FAMILY_IGNORED,
                        image,
                        subresource_range,
                        ..Default::default()
                    };
                    shared.device.cmd_pipeline_barrier(
                        cmd,
                        vk::PipelineStageFlags::TRANSFER,
                        vk::PipelineStageFlags::COMPUTE_SHADER,
                        vk::DependencyFlags::empty(),
                        &[],
                        &[],
                        &[to_shader_barrier],
                    );
                    let image_info = vk::DescriptorImageInfo {
                        sampler: shared.sampler,
                        image_view: view,
                        image_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                    };
                    let buffer_info = vk::DescriptorBufferInfo {
                        buffer: slot.payload.buffer,
                        offset: 0,
                        range: vk::WHOLE_SIZE,
                    };
                    let writes = [
                        vk::WriteDescriptorSet {
                            dst_set: slot.descriptor,
                            dst_binding: 0,
                            descriptor_type: vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
                            descriptor_count: 1,
                            p_image_info: &image_info,
                            ..Default::default()
                        },
                        vk::WriteDescriptorSet {
                            dst_set: slot.descriptor,
                            dst_binding: 1,
                            descriptor_type: vk::DescriptorType::STORAGE_BUFFER,
                            descriptor_count: 1,
                            p_buffer_info: &buffer_info,
                            ..Default::default()
                        },
                    ];
                    shared.device.update_descriptor_sets(&writes, &[]);
                    shared.device.cmd_bind_pipeline(
                        cmd,
                        vk::PipelineBindPoint::COMPUTE,
                        shared.pipeline,
                    );
                    shared.device.cmd_bind_descriptor_sets(
                        cmd,
                        vk::PipelineBindPoint::COMPUTE,
                        shared.pipeline_layout,
                        0,
                        &[slot.descriptor],
                        &[],
                    );
                    let pc = [self.width, self.height];
                    let pc_bytes = std::slice::from_raw_parts(pc.as_ptr() as *const u8, 8);
                    shared.device.cmd_push_constants(
                        cmd,
                        shared.pipeline_layout,
                        vk::ShaderStageFlags::COMPUTE,
                        0,
                        pc_bytes,
                    );
                    shared.device.cmd_dispatch(
                        cmd,
                        self.width.div_ceil(32),
                        self.height.div_ceil(16),
                        1,
                    );
                } else {
                    let region = [vk::BufferImageCopy {
                        buffer_offset: 0,
                        buffer_row_length: 0,
                        buffer_image_height: 0,
                        image_subresource: vk::ImageSubresourceLayers {
                            aspect_mask: vk::ImageAspectFlags::COLOR,
                            mip_level: 0,
                            base_array_layer: 0,
                            layer_count: 1,
                        },
                        image_offset: vk::Offset3D::default(),
                        image_extent: vk::Extent3D {
                            width: self.width,
                            height: self.height,
                            depth: 1,
                        },
                    }];
                    shared.device.cmd_copy_image_to_buffer(
                        cmd,
                        image,
                        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                        slot.payload.buffer,
                        &region,
                    );
                }
                let host_barrier = vk::MemoryBarrier {
                    src_access_mask: vk::AccessFlags::TRANSFER_WRITE
                        | vk::AccessFlags::SHADER_WRITE,
                    dst_access_mask: vk::AccessFlags::HOST_READ,
                    ..Default::default()
                };
                shared.device.cmd_pipeline_barrier(
                    cmd,
                    vk::PipelineStageFlags::TRANSFER | vk::PipelineStageFlags::COMPUTE_SHADER,
                    vk::PipelineStageFlags::HOST,
                    vk::DependencyFlags::empty(),
                    &[host_barrier],
                    &[],
                    &[],
                );
                shared
                    .device
                    .end_command_buffer(cmd)
                    .map_err(|e| vk_err("end_command_buffer", e))?;
                let submit = vk::SubmitInfo {
                    command_buffer_count: 1,
                    p_command_buffers: &cmd,
                    ..Default::default()
                };
                shared
                    .device
                    .reset_fences(&[slot.fence])
                    .map_err(|e| vk_err("reset_fences", e))?;
                shared
                    .device
                    .queue_submit(shared.queue, &[submit], slot.fence)
                    .map_err(|e| vk_err("queue_submit", e))?;
            }
            Ok(())
        })();
        let _ = active;
        if let Err(err) = record_and_submit {
            unsafe { destroy_transient_image(&shared.device, transient) };
            return Err(err);
        }
        Ok(transient)
    }

    pub fn release_slot(&mut self, slot: usize) {
        self.ring.lock().unwrap().release(slot);
    }
}

fn find_memory_type(
    instance: &ash::Instance,
    physical: vk::PhysicalDevice,
    bits: u32,
    flags: vk::MemoryPropertyFlags,
) -> Option<u32> {
    let props = unsafe { instance.get_physical_device_memory_properties(physical) };
    (0..props.memory_type_count).find(|&i| {
        (bits & (1 << i)) != 0
            && props.memory_types[i as usize]
                .property_flags
                .contains(flags)
    })
}

fn create_staging_buffer(
    device: &ash::Device,
    instance: &ash::Instance,
    physical: vk::PhysicalDevice,
    size: usize,
) -> RenderResult<StagingBuffer> {
    let buffer = unsafe {
        device.create_buffer(
            &vk::BufferCreateInfo {
                size: size as u64,
                usage: vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_DST,
                sharing_mode: vk::SharingMode::EXCLUSIVE,
                ..Default::default()
            },
            None,
        )
    }
    .map_err(|e| vk_err("create_buffer", e))?;
    let reqs = unsafe { device.get_buffer_memory_requirements(buffer) };
    let wanted = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_CACHED;
    let (memory_type, non_coherent) =
        match find_memory_type(instance, physical, reqs.memory_type_bits, wanted) {
            Some(t) => {
                let props = unsafe { instance.get_physical_device_memory_properties(physical) };
                (
                    t,
                    !props.memory_types[t as usize]
                        .property_flags
                        .contains(vk::MemoryPropertyFlags::HOST_COHERENT),
                )
            }
            None => {
                let t = find_memory_type(
                    instance,
                    physical,
                    reqs.memory_type_bits,
                    vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
                )
                .ok_or_else(|| unsupported("no HOST_VISIBLE memory type for staging buffer"))?;
                (t, false)
            }
        };
    let memory = unsafe {
        device.allocate_memory(
            &vk::MemoryAllocateInfo {
                allocation_size: reqs.size,
                memory_type_index: memory_type,
                ..Default::default()
            },
            None,
        )
    }
    .map_err(|e| vk_err("allocate_memory(staging)", e))?;
    unsafe { device.bind_buffer_memory(buffer, memory, 0) }
        .map_err(|e| vk_err("bind_buffer_memory", e))?;
    let ptr = unsafe { device.map_memory(memory, 0, reqs.size, vk::MemoryMapFlags::empty()) }
        .map_err(|e| vk_err("map_memory(staging)", e))? as *mut u8;
    Ok(StagingBuffer {
        buffer,
        memory,
        ptr,
        size,
        non_coherent,
    })
}

fn allocate_imported_memory(
    shared: &Shared,
    image: vk::Image,
    reqs: vk::MemoryRequirements,
    memory_type: u32,
    plane_fd: i32,
    use_dedicated: bool,
) -> RenderResult<vk::DeviceMemory> {
    let mut dedicated = vk::MemoryDedicatedAllocateInfo {
        image,
        ..Default::default()
    };
    let mut import = vk::ImportMemoryFdInfoKHR {
        handle_type: vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
        fd: -1,
        ..Default::default()
    };
    if use_dedicated {
        import.p_next = &mut dedicated as *mut _ as *mut std::ffi::c_void;
    }
    let mut out_memory: Option<vk::DeviceMemory> = None;
    let mut err_msg = None;
    let dup = import_fd_with_cleanup(plane_fd, |dup_fd| {
        import.fd = dup_fd;
        let alloc = vk::MemoryAllocateInfo {
            p_next: &import as *const _ as *const std::ffi::c_void,
            allocation_size: reqs.size,
            memory_type_index: memory_type,
            ..Default::default()
        };
        match unsafe { shared.device.allocate_memory(&alloc, None) } {
            Ok(m) => {
                out_memory = Some(m);
                true
            }
            Err(e) => {
                err_msg = Some(format!("{e}"));
                false
            }
        }
    })?;
    let _ = dup;
    out_memory.ok_or_else(|| vk_err("vkAllocateMemory(import)", err_msg.unwrap_or_default()))
}

fn wait_fence(device: &ash::Device, fence: vk::Fence, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(status) = unsafe { device.get_fence_status(fence) } {
            if status {
                return true;
            }
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn process_readback(
    shared: &Arc<Shared>,
    ring: &Arc<Mutex<CaptureRing>>,
    stale_discards: &Arc<Mutex<u64>>,
    req: ReadbackRequest,
    transparent_backend: bool,
) {
    let device = &shared.device;
    let slot = &shared.slots[req.staging_slot];
    let signaled = wait_fence(device, slot.fence, Duration::from_secs(5));
    let mut copied = false;
    let ok = if signaled {
        if slot.sentinel.non_coherent {
            let range = vk::MappedMemoryRange {
                memory: slot.sentinel.memory,
                offset: 0,
                size: vk::WHOLE_SIZE,
                ..Default::default()
            };
            unsafe {
                let _ = device.invalidate_mapped_memory_ranges(&[range]);
            }
        }
        let pixel = unsafe { *(slot.sentinel.ptr as *const [u8; 4]) };
        let token = decode_sentinel_pixel(pixel, req.format);
        finalize_capture_slot(
            &mut ring.lock().unwrap(),
            req.staging_slot,
            token,
            req.expected_token,
            || {
                copied = true;
                if slot.payload.non_coherent {
                    let range = vk::MappedMemoryRange {
                        memory: slot.payload.memory,
                        offset: 0,
                        size: vk::WHOLE_SIZE,
                        ..Default::default()
                    };
                    unsafe {
                        let _ = device.invalidate_mapped_memory_ranges(&[range]);
                    }
                }
                let src =
                    unsafe { std::slice::from_raw_parts(slot.payload.ptr, slot.payload.size) };
                let (w, h) = (req.pending.width, req.pending.height);
                let packed = if transparent_backend {
                    let mut bgra = vec![0u8; w as usize * h as usize * 4];
                    let unpremultiply =
                        req.config.transparent && req.config.alpha_mode == AlphaMode::Straight;
                    if req.format == PixelFormat::Rgba8 {
                        pack_rgba_to_shm(src, w, h, w as usize * 4, &mut bgra, unpremultiply)?;
                    } else {
                        pack_bgra_to_shm(src, w, h, w as usize * 4, &mut bgra, unpremultiply)?;
                    }
                    bgra
                } else {
                    let mut nv12 = vec![0u8; w as usize * h as usize * 3 / 2];
                    let y_len = w as usize * h as usize;
                    let (y_src_bytes, uv_src_bytes) = src.split_at(y_len);
                    // NV12 payload staging is tightly packed byte-wise; convert to word-aligned rows.
                    pack_nv12_to_shm(y_src_bytes, uv_src_bytes, w, h, w as usize, &mut nv12)?;
                    nv12
                };
                if let Some(shm) = &req.shm {
                    shm.write_slot(req.pending.slot_id, &packed)?;
                }
                Ok(())
            },
        )
    } else {
        ring.lock().unwrap().release(req.staging_slot);
        false
    };
    unsafe {
        destroy_transient_image(device, req.transient);
    }
    if ok {
        if let Some(cb) = &req.on_ready {
            cb(req.pending);
        }
    } else if !copied {
        *stale_discards.lock().unwrap() += 1;
        if let Some(cb) = &req.on_stale {
            cb(req.pending);
        }
    }
}

impl AcceleratedCaptureBackend for LinuxDmaBufCaptureBackend {
    fn name(&self) -> &'static str {
        "linux-dmabuf"
    }

    fn submit_paint(&mut self, _paint: &[u8]) -> RenderResult<()> {
        Err(unsupported(
            "submit_accelerated_paint must be used for DMA-BUF capture",
        ))
    }

    fn read_sentinel(&self, _paint: &[u8], _width: u32, _logical_height: u32) -> Option<u32> {
        None
    }

    fn copy_verified_to_shm(
        &mut self,
        _paint: &[u8],
        _shm: &WorkerShm,
        slot_id: usize,
        _config: &CaptureConfig,
    ) -> RenderResult<()> {
        self.release_slot(slot_id);
        Ok(())
    }

    fn release_slot(&mut self, slot_id: usize) {
        self.ring.lock().unwrap().release(slot_id);
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        unsafe {
            let _ = self.device.device_wait_idle();
            for slot in &self.slots {
                self.device.destroy_fence(slot.fence, None);
                self.device.destroy_buffer(slot.sentinel.buffer, None);
                self.device.free_memory(slot.sentinel.memory, None);
                self.device.destroy_buffer(slot.payload.buffer, None);
                self.device.free_memory(slot.payload.memory, None);
            }
            self.device.destroy_command_pool(self.command_pool, None);
            self.device
                .destroy_descriptor_pool(self.descriptor_pool, None);
            self.device.destroy_pipeline(self.pipeline, None);
            self.device
                .destroy_pipeline_layout(self.pipeline_layout, None);
            self.device
                .destroy_descriptor_set_layout(self.descriptor_set_layout, None);
            self.device.destroy_sampler(self.sampler, None);
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fd_count() -> usize {
        std::fs::read_dir("/proc/self/fd")
            .map(|d| d.count())
            .unwrap_or(0)
    }

    #[test]
    fn dup_ownership_failure_cleanup_leaves_zero_fd_delta_over_200_cycles() {
        let _fd_guard = crate::platform::FD_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let file = std::fs::File::open("/dev/null").unwrap();
        use std::os::fd::AsRawFd;
        let base_fd = file.as_raw_fd();
        // The libtest harness may transiently open/close fds on other test threads; settle on a
        // stable baseline before measuring our own 200 dup/close cycles.
        let before = stable_fd_count();
        for i in 0..200 {
            // Success handoff: emulate Vulkan closing the dup after ownership transfer.
            let owned = import_fd_with_cleanup(base_fd, |_| true).unwrap();
            unsafe { libc::close(owned) };
            // Failure before ownership: helper must close the dup itself.
            let err = import_fd_with_cleanup(base_fd, |_| false).unwrap_err();
            assert!(err.message.contains("VkAllocateMemory failed"), "cycle {i}");
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut after = fd_count();
        while after != before && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
            after = fd_count();
        }
        assert_eq!(before, after, "dup ownership cleanup leaked fds");
    }

    fn stable_fd_count() -> usize {
        let mut previous = fd_count();
        for _ in 0..50 {
            std::thread::sleep(Duration::from_millis(2));
            let current = fd_count();
            if current == previous {
                return current;
            }
            previous = current;
        }
        previous
    }

    #[test]
    fn nv12_shader_spirv_header_and_alignment_are_valid() {
        assert!(NV12_SHADER_SPV.len() >= 20);
        assert_eq!(NV12_SHADER_SPV.len() % 4, 0);
        let magic = u32::from_le_bytes(NV12_SHADER_SPV[0..4].try_into().unwrap());
        assert_eq!(magic, 0x0723_0203, "invalid SPIR-V magic");
        let version = u32::from_le_bytes(NV12_SHADER_SPV[4..8].try_into().unwrap());
        assert_ne!(version & 0xFFFF_0000, 0, "SPIR-V version word missing");
        let schema = u32::from_le_bytes(NV12_SHADER_SPV[16..20].try_into().unwrap());
        assert_eq!(schema, 0, "SPIR-V schema must be 0");
    }

    #[test]
    fn probe_is_graceful_on_cpu_only_hosts() {
        match LinuxDmaBufCaptureBackend::new(1920, 1080, PixelFormat::Nv12, 30) {
            Ok(backend) => {
                assert_eq!(backend.name(), "linux-dmabuf");
                assert_eq!(backend.pixel_format, PixelFormat::Nv12);
            }
            Err(err) => {
                assert!(
                    err.message.contains("LinuxDmaBuf capture unsupported"),
                    "{}",
                    err.message
                );
            }
        }
    }

    #[test]
    fn required_extensions_include_vulkan11_image_format_list_dependency() {
        let exts = required_extensions();
        assert!(exts.contains(&c"VK_KHR_external_memory_fd"));
        assert!(exts.contains(&c"VK_EXT_external_memory_dma_buf"));
        assert!(exts.contains(&c"VK_KHR_image_format_list"));
        assert!(exts.contains(&c"VK_EXT_image_drm_format_modifier"));
    }

    #[test]
    fn decode_spirv_words_produces_aligned_u32_words_and_rejects_corrupt_input() {
        let words = decode_spirv_words(NV12_SHADER_SPV).expect("valid embedded SPIR-V");
        assert_eq!(words.len() * 4, NV12_SHADER_SPV.len());
        assert_eq!(words[0], 0x0723_0203);
        assert_eq!((words.as_ptr() as usize) % std::mem::align_of::<u32>(), 0);

        assert!(decode_spirv_words(&[0u8; 16]).is_err());
        assert!(decode_spirv_words(&[0u8; 21]).is_err());
        assert!(decode_spirv_words(&[0u8; 24]).is_err());
    }

    #[test]
    fn build_dmabuf_plane_layouts_supports_multi_plane_modifiers_with_zero_size() {
        let single = [DmaBufPlaneSpec {
            stride: 5120,
            offset: 0,
            fd: 10,
        }];
        let layouts = build_dmabuf_plane_layouts(&single, 1280, 0).unwrap();
        assert_eq!(layouts.len(), 1);
        assert_eq!(layouts[0].offset, 0);
        assert_eq!(layouts[0].row_pitch, 5120);
        assert_eq!(layouts[0].size, 0, "VUID-02267 requires size == 0");

        // Multi-plane compressed modifier (e.g. AMD DCC / Intel CCS: primary + metadata planes).
        let multi = [
            DmaBufPlaneSpec {
                stride: 7680,
                offset: 0,
                fd: 11,
            },
            DmaBufPlaneSpec {
                stride: 256,
                offset: 8_294_400,
                fd: 11,
            },
            DmaBufPlaneSpec {
                stride: 64,
                offset: 8_359_936,
                fd: 12,
            },
        ];
        let layouts = build_dmabuf_plane_layouts(&multi, 1920, 0x0200_0000_0000_0001).unwrap();
        assert_eq!(layouts.len(), 3);
        for (layout, spec) in layouts.iter().zip(&multi) {
            assert_eq!(layout.offset, spec.offset);
            assert_eq!(layout.row_pitch, spec.stride as u64);
            assert_eq!(layout.size, 0);
            assert_eq!(layout.array_pitch, 0);
            assert_eq!(layout.depth_pitch, 0);
        }

        // Validation errors.
        assert!(build_dmabuf_plane_layouts(&[], 1280, 0).is_err());
        assert!(build_dmabuf_plane_layouts(&single, 1280, DRM_FORMAT_MOD_INVALID).is_err());
        assert!(build_dmabuf_plane_layouts(
            &[DmaBufPlaneSpec {
                stride: 100,
                offset: 0,
                fd: 10,
            }],
            1280,
            0
        )
        .is_err());
        assert!(build_dmabuf_plane_layouts(
            &[
                single[0],
                DmaBufPlaneSpec {
                    stride: 64,
                    offset: 4096,
                    fd: -1,
                }
            ],
            1280,
            0
        )
        .is_err());
    }

    #[test]
    fn dmabuf_planes_are_disjoint_distinguishes_shared_vs_distinct_fds() {
        use std::os::fd::AsRawFd;
        let _fd_guard = crate::platform::FD_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let f1 = std::fs::File::open("/dev/null").unwrap();
        let dup_fd = unsafe { libc::dup(f1.as_raw_fd()) };
        assert!(dup_fd >= 0);
        let shared_same_fd = [
            DmaBufPlaneSpec {
                stride: 256,
                offset: 0,
                fd: f1.as_raw_fd(),
            },
            DmaBufPlaneSpec {
                stride: 64,
                offset: 4096,
                fd: f1.as_raw_fd(),
            },
        ];
        assert!(!dmabuf_planes_are_disjoint(&shared_same_fd));

        let shared_dup_fd = [
            DmaBufPlaneSpec {
                stride: 256,
                offset: 0,
                fd: f1.as_raw_fd(),
            },
            DmaBufPlaneSpec {
                stride: 64,
                offset: 4096,
                fd: dup_fd,
            },
        ];
        assert!(!dmabuf_planes_are_disjoint(&shared_dup_fd));
        unsafe { libc::close(dup_fd) };

        let f2 = std::fs::File::open("/dev/zero").unwrap();
        let distinct = [
            DmaBufPlaneSpec {
                stride: 256,
                offset: 0,
                fd: f1.as_raw_fd(),
            },
            DmaBufPlaneSpec {
                stride: 64,
                offset: 0,
                fd: f2.as_raw_fd(),
            },
        ];
        assert!(dmabuf_planes_are_disjoint(&distinct));
    }
}
