//! Windows D3D11 accelerated OSR capture backend (Option A: 3-slot async staging ring +
//! GPU BGRA->NV12 via ID3D11VideoProcessor). Only compiled on Windows.

#![cfg(target_os = "windows")]

use super::{
    decode_dxgi_sentinel_bgra, finalize_capture_slot, format_adapter_luid_switch, pack_bgra_to_shm,
    pack_nv12_to_shm, parse_env_strict, parse_env_truthy, select_gpu_adapter_index,
    AcceleratedCaptureBackend, CaptureConfig, CaptureRing, GpuAdapterCandidate, PendingGpuFrame,
    CAPTURE_RING_DEPTH,
};
use crate::shm::WorkerShm;
use cef_rs_core::{AlphaMode, ErrorCode, PixelFormat, RenderResult, StructuredError};
use std::ffi::c_void;
use std::mem::{size_of, ManuallyDrop};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};
use windows::core::Interface;
use windows::Win32::Foundation::{HANDLE, HMODULE, RECT};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0,
    D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11Device1, ID3D11DeviceContext, ID3D11Query,
    ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor,
    ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_DEBUG, D3D11_CREATE_DEVICE_FLAG,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_QUERY_DESC,
    D3D11_QUERY_EVENT, D3D11_SDK_VERSION, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
    D3D11_VIDEO_PROCESSOR_COLOR_SPACE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
    D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE,
};

fn win_err(code: ErrorCode, context: &str, err: impl std::fmt::Display) -> StructuredError {
    StructuredError::new(
        code,
        format!("WinD3D11: {context} failed: {err}"),
        "Update the Windows GPU driver (D3D11 video processor support is required for NV12 capture).",
        false,
    )
}

fn create_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT,
    usage: windows::Win32::Graphics::Direct3D11::D3D11_USAGE,
    bind_flags: u32,
    cpu_access: u32,
) -> RenderResult<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: usage,
        BindFlags: bind_flags,
        CPUAccessFlags: cpu_access,
        MiscFlags: 0,
    };
    let mut texture: Option<ID3D11Texture2D> = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }
        .map_err(|e| win_err(ErrorCode::InternalError, "CreateTexture2D", e))?;
    texture.ok_or_else(|| {
        StructuredError::new(
            ErrorCode::InternalError,
            "WinD3D11: CreateTexture2D returned no texture.",
            "Retry or update the GPU driver.",
            false,
        )
    })
}

fn create_query(device: &ID3D11Device) -> RenderResult<ID3D11Query> {
    let desc = D3D11_QUERY_DESC {
        Query: D3D11_QUERY_EVENT,
        MiscFlags: 0,
    };
    let mut query: Option<ID3D11Query> = None;
    unsafe { device.CreateQuery(&desc, Some(&mut query)) }
        .map_err(|e| win_err(ErrorCode::InternalError, "CreateQuery(EVENT)", e))?;
    query.ok_or_else(|| {
        StructuredError::new(
            ErrorCode::InternalError,
            "WinD3D11: CreateQuery returned no query.",
            "Retry or update the GPU driver.",
            false,
        )
    })
}

struct GpuSlot {
    sentinel_staging: ID3D11Texture2D,
    nv12_gpu: Option<ID3D11Texture2D>,
    payload_staging: ID3D11Texture2D,
    fence: ID3D11Query,
    nv12_output_view: Option<ID3D11VideoProcessorOutputView>,
}

struct GpuState {
    context: ID3D11DeviceContext,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: Option<ID3D11VideoProcessorEnumerator>,
    processor: Option<ID3D11VideoProcessor>,
    slots: Vec<GpuSlot>,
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

enum ReadbackJob {
    Process(crate::platform::capture::win_d3d11::ReadbackRequest),
}

pub(crate) struct ReadbackRequest {
    staging_slot: usize,
    pending: PendingGpuFrame,
    expected_token: u32,
    shm: Option<Arc<WorkerShm>>,
    config: CaptureConfig,
    on_ready: Option<Arc<dyn Fn(PendingGpuFrame) + Send + Sync>>,
    on_stale: Option<Arc<dyn Fn(PendingGpuFrame) + Send + Sync>>,
}

/// CEF accelerated-paint capture backend for Windows D3D11.
pub struct WinD3D11CaptureBackend {
    device1: ID3D11Device1,
    gpu: Arc<Mutex<GpuState>>,
    ring: Arc<Mutex<CaptureRing>>,
    job_tx: mpsc::Sender<ReadbackJob>,
    pub width: u32,
    pub height: u32,
    pub pixel_format: PixelFormat,
    #[allow(dead_code)]
    pub transparent: bool,
    #[allow(dead_code)]
    pub stale_discards: Arc<Mutex<u64>>,
    adapter_luid: Option<(i32, u32)>,
    active: Option<ActivePaint>,
}

fn select_dxgi_hardware_adapter() -> RenderResult<Option<(IDXGIAdapter, (i32, u32))>> {
    let selector = std::env::var("CEF_RS_GPU_ADAPTER")
        .ok()
        .or_else(|| std::env::var("CEF_RS_ADAPTER_LUID").ok());
    let factory = match unsafe { CreateDXGIFactory1::<IDXGIFactory1>() } {
        Ok(f) => f,
        Err(_) => return Ok(None),
    };
    let mut adapters = Vec::new();
    let mut candidates = Vec::new();
    let mut idx = 0u32;
    while let Ok(adapter1) = unsafe { factory.EnumAdapters1(idx) } {
        idx = idx.saturating_add(1);
        let Ok(desc) = (unsafe { adapter1.GetDesc1() }) else {
            continue;
        };
        let end = desc
            .Description
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(desc.Description.len());
        let name = String::from_utf16_lossy(&desc.Description[..end])
            .trim()
            .to_string();
        let is_software = (desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) != 0;
        let luid = (desc.AdapterLuid.HighPart, desc.AdapterLuid.LowPart);
        candidates.push(GpuAdapterCandidate {
            name,
            vendor_id: desc.VendorId,
            is_discrete: desc.DedicatedVideoMemory > 0 && !is_software,
            is_software,
            luid: Some(luid),
            drm_node: None,
        });
        adapters.push((adapter1, luid));
    }
    let Some(chosen_idx) = select_gpu_adapter_index(&candidates, selector.as_deref(), false) else {
        if let Some(sel) = selector.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            return Err(StructuredError::new(
                ErrorCode::InvalidArguments,
                format!("WinD3D11: no DXGI adapter matched CEF_RS_GPU_ADAPTER='{sel}'."),
                "Pass a valid adapter index, vendor name, or '<HighPart>,<LowPart>' LUID.",
                false,
            ));
        }
        return Ok(None);
    };
    let (adapter1, luid) = adapters.swap_remove(chosen_idx);
    let adapter: IDXGIAdapter = adapter1
        .cast()
        .map_err(|e| win_err(ErrorCode::InternalError, "QueryInterface(IDXGIAdapter)", e))?;
    Ok(Some((adapter, luid)))
}

impl WinD3D11CaptureBackend {
    pub fn new(width: u32, height: u32, pixel_format: PixelFormat, fps: u32) -> RenderResult<Self> {
        Self::new_with_driver(width, height, pixel_format, fps, D3D_DRIVER_TYPE_HARDWARE)
    }

    /// Chromium `--use-adapter-luid=<HighPart>,<LowPart>` value for the selected hardware adapter
    /// so Chromium's GPU process and `WinD3D11CaptureBackend` stay pinned to the exact same GPU.
    pub fn adapter_luid_switch(&self) -> Option<String> {
        self.adapter_luid
            .map(|(high, low)| format_adapter_luid_switch(high, low))
    }

    fn new_with_driver(
        width: u32,
        height: u32,
        pixel_format: PixelFormat,
        fps: u32,
        driver: D3D_DRIVER_TYPE,
    ) -> RenderResult<Self> {
        if width == 0 || height == 0 {
            return Err(StructuredError::new(
                ErrorCode::InvalidArguments,
                "WinD3D11 capture requires positive dimensions.",
                "Use a valid resolution.",
                false,
            ));
        }
        let (selected_adapter, adapter_luid, effective_driver) =
            if driver == D3D_DRIVER_TYPE_HARDWARE {
                match select_dxgi_hardware_adapter()? {
                    Some((adapter, luid)) => (Some(adapter), Some(luid), D3D_DRIVER_TYPE_UNKNOWN),
                    None => (None, None, driver),
                }
            } else {
                (None, None, driver)
            };
        let base_flags = D3D11_CREATE_DEVICE_FLAG(
            D3D11_CREATE_DEVICE_BGRA_SUPPORT.0 | D3D11_CREATE_DEVICE_VIDEO_SUPPORT.0,
        );
        let d3d11_debug_env = std::env::var("CEF_RS_D3D11_DEBUG").ok();
        let want_debug = parse_env_truthy(d3d11_debug_env.as_deref());
        let strict_debug = parse_env_strict(d3d11_debug_env.as_deref());
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        let create_with = |flags: D3D11_CREATE_DEVICE_FLAG,
                           dev: &mut Option<ID3D11Device>,
                           ctx: &mut Option<ID3D11DeviceContext>| unsafe {
            D3D11CreateDevice(
                selected_adapter.as_ref(),
                effective_driver,
                HMODULE(std::ptr::null_mut()),
                flags,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(dev),
                None,
                Some(ctx),
            )
        };
        if want_debug {
            let debug_flags = D3D11_CREATE_DEVICE_FLAG(base_flags.0 | D3D11_CREATE_DEVICE_DEBUG.0);
            if let Err(err) = create_with(debug_flags, &mut device, &mut context) {
                if strict_debug {
                    return Err(win_err(
                        ErrorCode::InternalError,
                        "D3D11CreateDevice(DEBUG)",
                        err,
                    ));
                }
                eprintln!(
                    "[cef-rs-worker] WinD3D11: CEF_RS_D3D11_DEBUG requested but D3D11 SDK Layers unavailable ({err}); retrying without debug layer"
                );
                create_with(base_flags, &mut device, &mut context)
                    .map_err(|e| win_err(ErrorCode::InternalError, "D3D11CreateDevice", e))?;
            }
        } else {
            create_with(base_flags, &mut device, &mut context)
                .map_err(|e| win_err(ErrorCode::InternalError, "D3D11CreateDevice", e))?;
        }
        let device = device.ok_or_else(|| {
            StructuredError::new(
                ErrorCode::InternalError,
                "WinD3D11: D3D11CreateDevice returned no device.",
                "Update the GPU driver.",
                false,
            )
        })?;
        let context = context.ok_or_else(|| {
            StructuredError::new(
                ErrorCode::InternalError,
                "WinD3D11: D3D11CreateDevice returned no immediate context.",
                "Update the GPU driver.",
                false,
            )
        })?;
        let device1: ID3D11Device1 = device
            .cast()
            .map_err(|e| win_err(ErrorCode::InternalError, "QueryInterface(ID3D11Device1)", e))?;
        let video_device: ID3D11VideoDevice = device.cast().map_err(|e| {
            win_err(
                ErrorCode::InternalError,
                "QueryInterface(ID3D11VideoDevice)",
                e,
            )
        })?;
        let video_context: ID3D11VideoContext = context.cast().map_err(|e| {
            win_err(
                ErrorCode::InternalError,
                "QueryInterface(ID3D11VideoContext)",
                e,
            )
        })?;

        let transparent = pixel_format == PixelFormat::Bgra8;
        let (enumerator, processor) = if transparent {
            (None, None)
        } else {
            let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL {
                    Numerator: fps.max(1),
                    Denominator: 1,
                },
                InputWidth: width,
                InputHeight: height + 2,
                OutputFrameRate: DXGI_RATIONAL {
                    Numerator: fps.max(1),
                    Denominator: 1,
                },
                OutputWidth: width,
                OutputHeight: height,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            };
            let enumerator = unsafe { video_device.CreateVideoProcessorEnumerator(&desc) }
                .map_err(|e| {
                    win_err(
                        ErrorCode::InternalError,
                        "CreateVideoProcessorEnumerator",
                        e,
                    )
                })?;
            let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0) }
                .map_err(|e| win_err(ErrorCode::InternalError, "CreateVideoProcessor", e))?;
            let dst_rect = RECT {
                left: 0,
                top: 0,
                right: width as i32,
                bottom: height as i32,
            };
            // BT.709 matrix (bit 2), full-range RGB input, limited-range? keep playback usage.
            let color_space = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 1 << 2 };
            unsafe {
                video_context.VideoProcessorSetStreamFrameFormat(
                    &processor,
                    0,
                    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                );
                video_context.VideoProcessorSetStreamSourceRect(
                    &processor,
                    0,
                    true,
                    Some(&dst_rect),
                );
                video_context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&dst_rect));
                video_context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&dst_rect));
                video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &color_space);
                video_context.VideoProcessorSetOutputColorSpace(&processor, &color_space);
            }
            (Some(enumerator), Some(processor))
        };

        let mut slots = Vec::with_capacity(CAPTURE_RING_DEPTH);
        for idx in 0..CAPTURE_RING_DEPTH {
            let sentinel_staging = create_texture(
                &device,
                1,
                1,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                D3D11_USAGE_STAGING,
                0,
                D3D11_CPU_ACCESS_READ.0 as u32,
            )?;
            let (nv12_gpu, payload_staging, nv12_output_view) = if transparent {
                let payload = create_texture(
                    &device,
                    width,
                    height,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    D3D11_USAGE_STAGING,
                    0,
                    D3D11_CPU_ACCESS_READ.0 as u32,
                )?;
                (None, payload, None)
            } else {
                let nv12 = create_texture(
                    &device,
                    width,
                    height,
                    DXGI_FORMAT_NV12,
                    D3D11_USAGE_DEFAULT,
                    D3D11_BIND_RENDER_TARGET.0 as u32 | D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    0,
                )?;
                let payload = create_texture(
                    &device,
                    width,
                    height,
                    DXGI_FORMAT_NV12,
                    D3D11_USAGE_STAGING,
                    0,
                    D3D11_CPU_ACCESS_READ.0 as u32,
                )?;
                let view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                    },
                };
                let mut view: Option<ID3D11VideoProcessorOutputView> = None;
                unsafe {
                    video_device.CreateVideoProcessorOutputView(
                        &nv12,
                        enumerator.as_ref().unwrap(),
                        &view_desc,
                        Some(&mut view),
                    )
                }
                .map_err(|e| {
                    win_err(
                        ErrorCode::InternalError,
                        "CreateVideoProcessorOutputView",
                        e,
                    )
                })?;
                let view = view.ok_or_else(|| {
                    StructuredError::new(
                        ErrorCode::InternalError,
                        format!("WinD3D11: output view {idx} was not created."),
                        "Update the GPU driver.",
                        false,
                    )
                })?;
                (Some(nv12), payload, Some(view))
            };
            let fence = create_query(&device)?;
            slots.push(GpuSlot {
                sentinel_staging,
                nv12_gpu,
                payload_staging,
                fence,
                nv12_output_view,
            });
        }

        let ring = Arc::new(Mutex::new(CaptureRing::new()));
        let gpu = Arc::new(Mutex::new(GpuState {
            context,
            video_device,
            video_context,
            enumerator,
            processor,
            slots,
        }));
        let stale_discards = Arc::new(Mutex::new(0u64));
        let (job_tx, job_rx) = mpsc::channel::<ReadbackJob>();
        let thread_gpu = Arc::clone(&gpu);
        let thread_ring = Arc::clone(&ring);
        let thread_stale = Arc::clone(&stale_discards);
        std::thread::Builder::new()
            .name("cef-win-d3d11-readback".to_string())
            .spawn(move || {
                while let Ok(ReadbackJob::Process(req)) = job_rx.recv() {
                    process_readback(&thread_gpu, &thread_ring, &thread_stale, req, transparent);
                }
            })
            .map_err(|e| win_err(ErrorCode::InternalError, "spawn readback thread", e))?;

        Ok(Self {
            device1,
            gpu,
            ring,
            job_tx,
            width,
            height,
            pixel_format,
            transparent,
            stale_discards,
            adapter_luid,
            active: None,
        })
    }

    /// Called on the UI thread before `submit_accelerated_paint` to attach frame/SHM metadata.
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

    /// CEF UI-thread entry point: OpenSharedResource1, enqueue GPU copy/video-processor blit,
    /// fence+flush, drop shared texture immediately. Never calls Map().
    pub fn submit_accelerated_paint(
        &mut self,
        info: &cef::AcceleratedPaintInfo,
    ) -> RenderResult<PendingGpuFrame> {
        if info.shared_texture_handle.is_null() {
            return Err(StructuredError::new(
                ErrorCode::InternalError,
                "WinD3D11: accelerated paint has a null shared texture handle.",
                "Verify CEF shared_texture_enabled and GPU backend.",
                true,
            ));
        }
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
        let slot = {
            let mut ring = self.ring.lock().unwrap();
            let deadline = Instant::now() + Duration::from_millis(50);
            loop {
                if let Some(slot) = ring.acquire() {
                    break slot;
                }
                if Instant::now() >= deadline {
                    return Err(StructuredError::new(
                        ErrorCode::InternalError,
                        "WinD3D11: all 3 staging ring slots are busy.",
                        "Reduce worker count or stalled GPU reads.",
                        true,
                    ));
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        let shared: ID3D11Texture2D = unsafe {
            self.device1
                .OpenSharedResource1(HANDLE(info.shared_texture_handle))
        }
        .map_err(|e| win_err(ErrorCode::InternalError, "OpenSharedResource1", e))?;

        let submit_result = (|| -> RenderResult<()> {
            let gpu = self.gpu.lock().unwrap();
            let dst = &gpu.slots[slot];
            let sentinel_box = D3D11_BOX {
                left: 1,
                top: self.height,
                front: 0,
                right: 2,
                bottom: self.height + 1,
                back: 1,
            };
            unsafe {
                gpu.context.CopySubresourceRegion(
                    &dst.sentinel_staging,
                    0,
                    0,
                    0,
                    0,
                    &shared,
                    0,
                    Some(&sentinel_box),
                );
            }
            if self.pixel_format == PixelFormat::Nv12 {
                let input_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    FourCC: 0,
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPIV {
                            MipSlice: 0,
                            ArraySlice: 0,
                        },
                    },
                };
                let enumerator = gpu.enumerator.as_ref().ok_or_else(|| {
                    StructuredError::new(
                        ErrorCode::InternalError,
                        "WinD3D11: video processor enumerator missing for NV12 capture.",
                        "Use --capture-mode cpu or --transparent.",
                        false,
                    )
                })?;
                let processor = gpu.processor.as_ref().ok_or_else(|| {
                    StructuredError::new(
                        ErrorCode::InternalError,
                        "WinD3D11: video processor missing for NV12 capture.",
                        "Use --capture-mode cpu or --transparent.",
                        false,
                    )
                })?;
                let mut input_view: Option<ID3D11VideoProcessorInputView> = None;
                unsafe {
                    gpu.video_device.CreateVideoProcessorInputView(
                        &shared,
                        enumerator,
                        &input_desc,
                        Some(&mut input_view),
                    )
                }
                .map_err(|e| {
                    win_err(ErrorCode::InternalError, "CreateVideoProcessorInputView", e)
                })?;
                let input_view = input_view.ok_or_else(|| {
                    StructuredError::new(
                        ErrorCode::InternalError,
                        "WinD3D11: input view was not created.",
                        "Update the GPU driver.",
                        false,
                    )
                })?;
                let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                    Enable: windows::core::BOOL(1),
                    pInputSurface: ManuallyDrop::new(Some(input_view)),
                    ..Default::default()
                };
                let output_view = dst.nv12_output_view.as_ref().ok_or_else(|| {
                    StructuredError::new(
                        ErrorCode::InternalError,
                        "WinD3D11: NV12 output view missing.",
                        "Update the GPU driver.",
                        false,
                    )
                })?;
                let blt = unsafe {
                    gpu.video_context.VideoProcessorBlt(
                        processor,
                        output_view,
                        0,
                        std::slice::from_ref(&stream),
                    )
                };
                // SAFETY: drop our view reference after the blit.
                unsafe { ManuallyDrop::drop(&mut stream.pInputSurface) };
                blt.map_err(|e| win_err(ErrorCode::InternalError, "VideoProcessorBlt", e))?;
                let nv12_gpu = dst.nv12_gpu.as_ref().ok_or_else(|| {
                    StructuredError::new(
                        ErrorCode::InternalError,
                        "WinD3D11: NV12 GPU texture missing.",
                        "Update the GPU driver.",
                        false,
                    )
                })?;
                unsafe {
                    gpu.context.CopyResource(&dst.payload_staging, nv12_gpu);
                }
            } else {
                let full_box = D3D11_BOX {
                    left: 0,
                    top: 0,
                    front: 0,
                    right: self.width,
                    bottom: self.height,
                    back: 1,
                };
                unsafe {
                    gpu.context.CopySubresourceRegion(
                        &dst.payload_staging,
                        0,
                        0,
                        0,
                        0,
                        &shared,
                        0,
                        Some(&full_box),
                    );
                }
            }
            unsafe {
                gpu.context.End(&dst.fence);
                gpu.context.Flush();
            }
            Ok(())
        })();
        // Drop the shared texture immediately on the UI thread, even if the blit failed.
        drop(shared);
        if let Err(err) = submit_result {
            self.ring.lock().unwrap().release(slot);
            return Err(err);
        }
        let pending = PendingGpuFrame::new(
            active.tab_id,
            active.frame,
            active.shm_slot,
            self.width,
            self.height,
        );
        let _ = self.job_tx.send(ReadbackJob::Process(ReadbackRequest {
            staging_slot: slot,
            pending,
            expected_token: active.expected_token,
            shm: active.shm,
            config: active.config,
            on_ready: active.on_ready,
            on_stale: active.on_stale,
        }));
        Ok(pending)
    }

    #[allow(dead_code)]
    pub fn signal_token(&self, slot: usize) -> Option<u32> {
        wait_fence(&self.gpu, slot, Duration::from_secs(2))?;
        let gpu = self.gpu.lock().unwrap();
        let mapped = map_read(&gpu, &gpu.slots[slot].sentinel_staging).ok()?;
        let pixel = unsafe { *(mapped.pData as *const [u8; 4]) };
        unsafe { gpu.context.Unmap(&gpu.slots[slot].sentinel_staging, 0) };
        decode_dxgi_sentinel_bgra(pixel)
    }

    pub fn release_slot(&mut self, slot: usize) {
        self.ring.lock().unwrap().release(slot);
    }
}

fn map_read(gpu: &GpuState, texture: &ID3D11Texture2D) -> RenderResult<D3D11_MAPPED_SUBRESOURCE> {
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe {
        gpu.context
            .Map(texture, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
    }
    .map_err(|e| win_err(ErrorCode::InternalError, "Map(staging)", e))?;
    Ok(mapped)
}

/// Polls the D3D11 event query while releasing `gpu` between 1ms sleeps so the CEF UI thread's
/// `submit_accelerated_paint` can enqueue subsequent frames into the 3-slot staging ring without
/// stalling behind readback completion.
fn wait_fence(gpu: &Arc<Mutex<GpuState>>, slot: usize, timeout: Duration) -> Option<()> {
    let deadline = Instant::now() + timeout;
    let mut data: u64 = 0;
    loop {
        let ok = {
            let guard = gpu.lock().unwrap();
            if slot >= guard.slots.len() {
                return None;
            }
            let fence = &guard.slots[slot].fence;
            unsafe {
                guard.context.GetData(
                    fence,
                    Some(&mut data as *mut u64 as *mut c_void),
                    size_of::<u64>() as u32,
                    0,
                )
            }
            .is_ok()
        };
        if ok {
            return Some(());
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn process_readback(
    gpu: &Arc<Mutex<GpuState>>,
    ring: &Arc<Mutex<CaptureRing>>,
    stale_discards: &Arc<Mutex<u64>>,
    req: ReadbackRequest,
    transparent: bool,
) {
    let token = wait_fence(gpu, req.staging_slot, Duration::from_secs(5)).and_then(|()| {
        let gpu_guard = gpu.lock().unwrap();
        let mapped = map_read(
            &gpu_guard,
            &gpu_guard.slots[req.staging_slot].sentinel_staging,
        )
        .ok()?;
        let pixel = unsafe { *(mapped.pData as *const [u8; 4]) };
        unsafe {
            gpu_guard
                .context
                .Unmap(&gpu_guard.slots[req.staging_slot].sentinel_staging, 0)
        };
        decode_dxgi_sentinel_bgra(pixel)
    });
    let mut copied = false;
    let ok = finalize_capture_slot(
        &mut ring.lock().unwrap(),
        req.staging_slot,
        token,
        req.expected_token,
        || {
            copied = true;
            let gpu_guard = gpu.lock().unwrap();
            let slot = &gpu_guard.slots[req.staging_slot];
            let mapped = map_read(&gpu_guard, &slot.payload_staging)?;
            let result = (|| -> RenderResult<()> {
                let (width, height) = (req.pending.width, req.pending.height);
                let pitch = mapped.RowPitch as usize;
                let is_bgra = transparent || req.config.transparent;
                let total = if is_bgra {
                    pitch.saturating_mul(height as usize)
                } else {
                    // NV12: Y plane + UV plane share RowPitch; mapped view covers both.
                    pitch.saturating_mul(height as usize + height as usize / 2)
                };
                if mapped.pData.is_null() {
                    return Err(StructuredError::new(
                        ErrorCode::InternalError,
                        "WinD3D11: Map returned null pData.",
                        "Retry the render.",
                        true,
                    ));
                }
                let src = unsafe { std::slice::from_raw_parts(mapped.pData as *const u8, total) };
                let packed = if is_bgra {
                    let mut bgra = vec![0u8; width as usize * height as usize * 4];
                    let unpremultiply =
                        req.config.transparent && req.config.alpha_mode == AlphaMode::Straight;
                    pack_bgra_to_shm(src, width, height, pitch, &mut bgra, unpremultiply)?;
                    bgra
                } else {
                    let y_len = pitch.saturating_mul(height as usize);
                    let uv_len = pitch.saturating_mul(height as usize / 2);
                    let y_src = &src[..src.len().min(y_len)];
                    let uv_src = &src[y_len.min(src.len())..(y_len + uv_len).min(src.len())];
                    let mut nv12 = vec![0u8; width as usize * height as usize * 3 / 2];
                    pack_nv12_to_shm(y_src, uv_src, width, height, pitch, &mut nv12)?;
                    nv12
                };
                if let Some(shm) = &req.shm {
                    shm.write_slot(req.pending.slot_id, &packed)?;
                }
                Ok(())
            })();
            unsafe { gpu_guard.context.Unmap(&slot.payload_staging, 0) };
            result
        },
    );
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

impl AcceleratedCaptureBackend for WinD3D11CaptureBackend {
    fn name(&self) -> &'static str {
        "win-d3d11"
    }

    fn submit_paint(&mut self, _paint: &[u8]) -> RenderResult<()> {
        Err(StructuredError::new(
            ErrorCode::InternalError,
            "WinD3D11 requires on_accelerated_paint, not CPU OnPaint buffers.",
            "Use submit_accelerated_paint from on_accelerated_paint.",
            false,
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

/// WARP/device smoke test; skips gracefully on runners without a D3D11 adapter.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn d3d11_warp_device_smoke_or_graceful_skip() {
        match WinD3D11CaptureBackend::new_with_driver(
            160,
            90,
            PixelFormat::Bgra8,
            30,
            windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP,
        ) {
            Ok(backend) => {
                assert_eq!(backend.width, 160);
                assert_eq!(backend.height, 90);
                assert_eq!(backend.pixel_format, PixelFormat::Bgra8);
            }
            Err(err) => {
                eprintln!("skipping D3D11 WARP smoke test (no adapter/video processor): {err}");
            }
        }
    }
}
