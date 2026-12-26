//! macOS Apple Silicon IOSurface + Metal accelerated OSR capture backend.

#![cfg(target_os = "macos")]

use super::{
    decode_sentinel_pixel, finalize_capture_slot, pack_bgra_to_shm, pack_nv12_to_shm,
    pack_rgba_to_shm, AcceleratedCaptureBackend, CaptureConfig, CaptureRing, PendingGpuFrame,
    CAPTURE_RING_DEPTH,
};
use crate::shm::WorkerShm;
use cef_rs_core::{AlphaMode, ErrorCode, PixelFormat, RenderResult, StructuredError};
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_foundation::{NSError, NSString};
use objc2_io_surface::IOSurfaceRef;
use objc2_metal::{
    MTLBlitCommandEncoder, MTLBuffer, MTLCommandBuffer, MTLCommandBufferStatus, MTLCommandEncoder,
    MTLCommandQueue, MTLComputeCommandEncoder, MTLComputePipelineState,
    MTLCreateSystemDefaultDevice, MTLDevice, MTLLibrary, MTLOrigin, MTLPixelFormat,
    MTLResourceOptions, MTLSize, MTLStorageMode, MTLTextureDescriptor, MTLTextureUsage,
};
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;

pub const NV12_METAL_SOURCE: &str = include_str!("shaders/nv12_convert.metal");

fn unsupported(msg: impl Into<String>) -> StructuredError {
    StructuredError::new(
        ErrorCode::InternalError,
        format!("MacIoSurface capture unsupported: {}", msg.into()),
        "Use --capture-mode auto or cpu to fall back to CpuOnPaint.",
        false,
    )
}

fn metal_error(context: &str, err: Retained<NSError>) -> StructuredError {
    StructuredError::new(
        ErrorCode::InternalError,
        format!(
            "MacIoSurface Metal {context} failed: {}",
            err.localizedDescription()
        ),
        "Update macOS/Metal or use --capture-mode cpu.",
        false,
    )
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

/// Raw shared-buffer memory view passed to the readback thread. Backing `MTLBuffer`s stay alive
/// in the backend until after the readback thread is joined in Drop.
#[derive(Clone, Copy)]
struct SharedBufferView {
    sentinel: *const u8,
    payload: *const u8,
    payload_len: usize,
}

unsafe impl Send for SharedBufferView {}

struct ReadbackRequest {
    staging_slot: usize,
    pending: PendingGpuFrame,
    expected_token: u32,
    shm: Option<Arc<WorkerShm>>,
    config: CaptureConfig,
    format: PixelFormat,
    buffers: SharedBufferView,
    on_ready: Option<Arc<dyn Fn(PendingGpuFrame) + Send + Sync>>,
    on_stale: Option<Arc<dyn Fn(PendingGpuFrame) + Send + Sync>>,
}

enum ReadbackJob {
    Process(ReadbackRequest),
}

pub struct MacOsIoSurfaceCaptureBackend {
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    nv12_pipeline: Retained<ProtocolObject<dyn MTLComputePipelineState>>,
    sentinel_buffers: Vec<Retained<ProtocolObject<dyn MTLBuffer>>>,
    payload_buffers: Vec<Retained<ProtocolObject<dyn MTLBuffer>>>,
    ring: Arc<Mutex<CaptureRing>>,
    job_tx: Option<mpsc::Sender<ReadbackJob>>,
    readback_handle: Option<JoinHandle<()>>,
    pub width: u32,
    pub height: u32,
    pub pixel_format: PixelFormat,
    active: Option<ActivePaint>,
}

impl MacOsIoSurfaceCaptureBackend {
    pub fn new(
        width: u32,
        height: u32,
        pixel_format: PixelFormat,
        _fps: u32,
    ) -> RenderResult<Self> {
        let nv12_width_ok = pixel_format != PixelFormat::Nv12 || width.is_multiple_of(4);
        if width == 0 || height == 0 || !nv12_width_ok || !height.is_multiple_of(2) {
            return Err(unsupported(format!(
                "Metal capture requires even dimensions (and width divisible by 4 for NV12), got {width}x{height} ({pixel_format:?})"
            )));
        }
        let device = MTLCreateSystemDefaultDevice().ok_or_else(|| {
            unsupported("MTLCreateSystemDefaultDevice() returned nil (no Metal GPU)")
        })?;
        let queue = device
            .newCommandQueue()
            .ok_or_else(|| unsupported("newCommandQueue returned nil"))?;
        let source = NSString::from_str(NV12_METAL_SOURCE);
        let library = device
            .newLibraryWithSource_options_error(&source, None)
            .map_err(|err| metal_error("newLibraryWithSource", err))?;
        let function_name = NSString::from_str("nv12_convert");
        let function = library
            .newFunctionWithName(&function_name)
            .ok_or_else(|| unsupported("MSL function nv12_convert not found"))?;
        let nv12_pipeline = device
            .newComputePipelineStateWithFunction_error(&function)
            .map_err(|err| metal_error("newComputePipelineState", err))?;

        let payload_len = if pixel_format == PixelFormat::Nv12 {
            (width as usize) * (height as usize) * 3 / 2
        } else {
            (width as usize) * (height as usize) * 4
        };
        let mut sentinel_buffers = Vec::with_capacity(CAPTURE_RING_DEPTH);
        let mut payload_buffers = Vec::with_capacity(CAPTURE_RING_DEPTH);
        for _ in 0..CAPTURE_RING_DEPTH {
            let sentinel = device
                .newBufferWithLength_options(4, MTLResourceOptions::StorageModeShared)
                .ok_or_else(|| unsupported("newBufferWithLength(sentinel) returned nil"))?;
            let payload = device
                .newBufferWithLength_options(payload_len, MTLResourceOptions::StorageModeShared)
                .ok_or_else(|| unsupported("newBufferWithLength(payload) returned nil"))?;
            sentinel_buffers.push(sentinel);
            payload_buffers.push(payload);
        }
        let ring = Arc::new(Mutex::new(CaptureRing::new()));
        let (job_tx, job_rx) = mpsc::channel::<ReadbackJob>();
        let readback_ring = Arc::clone(&ring);
        let readback_handle = std::thread::Builder::new()
            .name("cef-macos-iosurface-readback".to_string())
            .spawn(move || {
                while let Ok(ReadbackJob::Process(req)) = job_rx.recv() {
                    process_readback(&readback_ring, req);
                }
            })
            .map_err(|e| unsupported(format!("spawn readback thread: {e}")))?;
        Ok(Self {
            device,
            queue,
            nv12_pipeline,
            sentinel_buffers,
            payload_buffers,
            ring,
            job_tx: Some(job_tx),
            readback_handle: Some(readback_handle),
            width,
            height,
            pixel_format,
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

    /// CEF accelerated paint entry point on the UI thread.
    pub fn submit_accelerated_paint(
        &mut self,
        info: &cef::AcceleratedPaintInfo,
    ) -> RenderResult<PendingGpuFrame> {
        if info.shared_texture_io_surface.is_null() {
            return Err(unsupported("shared_texture_io_surface is null"));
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
            ring.acquire().ok_or_else(|| {
                StructuredError::new(
                    ErrorCode::InternalError,
                    "MacIoSurface: all 3 staging ring slots are busy.",
                    "Reduce worker count or wait for readback.",
                    true,
                )
            })?
        };
        let format = match info.format {
            cef::ColorType::RGBA_8888 => MTLPixelFormat::RGBA8Unorm,
            _ => MTLPixelFormat::BGRA8Unorm,
        };
        let descriptor = unsafe {
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                format,
                self.width as _,
                (self.height + 2) as _,
                false,
            )
        };
        descriptor.setStorageMode(MTLStorageMode::Shared);
        descriptor.setUsage(MTLTextureUsage::ShaderRead);
        let surface = unsafe { &*(info.shared_texture_io_surface as *const IOSurfaceRef) };
        let texture =
            match self
                .device
                .newTextureWithDescriptor_iosurface_plane(&descriptor, surface, 0)
            {
                Some(texture) => texture,
                None => {
                    self.ring.lock().unwrap().release(slot);
                    return Err(unsupported(
                        "newTextureWithDescriptor:iosurface:plane: returned nil",
                    ));
                }
            };
        let sentinel_buf = &self.sentinel_buffers[slot];
        let payload_buf = &self.payload_buffers[slot];
        let command_buffer = match self.queue.commandBuffer() {
            Some(cb) => cb,
            None => {
                self.ring.lock().unwrap().release(slot);
                return Err(unsupported("MTLCommandQueue returned nil command buffer"));
            }
        };

        let encode_result: RenderResult<()> = (|| {
            if self.pixel_format == PixelFormat::Bgra8 {
                let blit = command_buffer
                    .blitCommandEncoder()
                    .ok_or_else(|| unsupported("blitCommandEncoder returned nil"))?;
                let sentinel_origin = MTLOrigin {
                    x: 1,
                    y: self.height as _,
                    z: 0,
                };
                let one = MTLSize {
                    width: 1,
                    height: 1,
                    depth: 1,
                };
                unsafe {
                    blit.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toBuffer_destinationOffset_destinationBytesPerRow_destinationBytesPerImage(
                        &texture,
                        0,
                        0,
                        sentinel_origin,
                        one,
                        sentinel_buf,
                        0,
                        4,
                        4,
                    );
                    let origin = MTLOrigin { x: 0, y: 0, z: 0 };
                    let full = MTLSize {
                        width: self.width as _,
                        height: self.height as _,
                        depth: 1,
                    };
                    blit.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toBuffer_destinationOffset_destinationBytesPerRow_destinationBytesPerImage(
                        &texture,
                        0,
                        0,
                        origin,
                        full,
                        payload_buf,
                        0,
                        (self.width as usize * 4) as _,
                        (self.width as usize * self.height as usize * 4) as _,
                    );
                }
                blit.endEncoding();
            } else {
                let blit = command_buffer
                    .blitCommandEncoder()
                    .ok_or_else(|| unsupported("blitCommandEncoder returned nil"))?;
                let sentinel_origin = MTLOrigin {
                    x: 1,
                    y: self.height as _,
                    z: 0,
                };
                let one = MTLSize {
                    width: 1,
                    height: 1,
                    depth: 1,
                };
                unsafe {
                    blit.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toBuffer_destinationOffset_destinationBytesPerRow_destinationBytesPerImage(
                        &texture,
                        0,
                        0,
                        sentinel_origin,
                        one,
                        sentinel_buf,
                        0,
                        4,
                        4,
                    );
                }
                blit.endEncoding();
                let compute = command_buffer
                    .computeCommandEncoder()
                    .ok_or_else(|| unsupported("computeCommandEncoder returned nil"))?;
                compute.setComputePipelineState(&self.nv12_pipeline);
                unsafe {
                    compute.setTexture_atIndex(Some(&texture), 0);
                    compute.setBuffer_offset_atIndex(Some(payload_buf), 0, 0);
                    let size: [u32; 2] = [self.width, self.height];
                    let bytes = NonNull::new_unchecked(size.as_ptr() as *mut c_void);
                    compute.setBytes_length_atIndex(bytes, 8, 1);
                }
                let groups = MTLSize {
                    width: self.width.div_ceil(32) as _,
                    height: self.height.div_ceil(16) as _,
                    depth: 1,
                };
                let threads = MTLSize {
                    width: 8,
                    height: 8,
                    depth: 1,
                };
                compute.dispatchThreadgroups_threadsPerThreadgroup(groups, threads);
                compute.endEncoding();
            }
            Ok(())
        })();
        if let Err(err) = encode_result {
            self.ring.lock().unwrap().release(slot);
            return Err(err);
        }
        command_buffer.commit();
        // CEF may reuse the IOSurface after on_accelerated_paint returns, so synchronize the GPU
        // read here; CPU SHM packing still happens on the dedicated readback thread.
        command_buffer.waitUntilCompleted();
        if command_buffer.status() != MTLCommandBufferStatus::Completed {
            self.ring.lock().unwrap().release(slot);
            return Err(unsupported(format!(
                "Metal command buffer did not complete (status={:?})",
                command_buffer.status()
            )));
        }
        drop(texture);

        let pending = PendingGpuFrame::new(
            active.tab_id,
            active.frame,
            active.shm_slot,
            self.width,
            self.height,
        );
        let buffers = SharedBufferView {
            sentinel: sentinel_buf.contents().as_ptr() as *const u8,
            payload: payload_buf.contents().as_ptr() as *const u8,
            payload_len: payload_buf.length(),
        };
        let format = match info.format {
            cef::ColorType::RGBA_8888 => PixelFormat::Rgba8,
            _ => PixelFormat::Bgra8,
        };
        let tx = self
            .job_tx
            .as_ref()
            .ok_or_else(|| unsupported("readback channel closed"))?;
        if tx
            .send(ReadbackJob::Process(ReadbackRequest {
                staging_slot: slot,
                pending,
                expected_token: active.expected_token,
                shm: active.shm,
                config: active.config,
                format,
                buffers,
                on_ready: active.on_ready,
                on_stale: active.on_stale,
            }))
            .is_err()
        {
            self.ring.lock().unwrap().release(slot);
            return Err(unsupported("readback thread disconnected"));
        }
        Ok(pending)
    }

    pub fn release_slot(&mut self, slot: usize) {
        self.ring.lock().unwrap().release(slot);
    }
}

fn process_readback(ring: &Arc<Mutex<CaptureRing>>, req: ReadbackRequest) {
    let pixel = unsafe {
        [
            *req.buffers.sentinel,
            *req.buffers.sentinel.add(1),
            *req.buffers.sentinel.add(2),
            *req.buffers.sentinel.add(3),
        ]
    };
    let token = decode_sentinel_pixel(pixel, req.format);
    let ok = finalize_capture_slot(
        &mut ring.lock().unwrap(),
        req.staging_slot,
        token,
        req.expected_token,
        || {
            let src =
                unsafe { std::slice::from_raw_parts(req.buffers.payload, req.buffers.payload_len) };
            let (w, h) = (req.pending.width, req.pending.height);
            let packed = if req.config.transparent
                || req.buffers.payload_len == w as usize * h as usize * 4
            {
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
                let y_len = w as usize * h as usize;
                let (y, uv) = src.split_at(y_len);
                let mut nv12 = vec![0u8; w as usize * h as usize * 3 / 2];
                pack_nv12_to_shm(y, uv, w, h, w as usize, &mut nv12)?;
                nv12
            };
            if let Some(shm) = &req.shm {
                shm.write_slot(req.pending.slot_id, &packed)?;
            }
            Ok(())
        },
    );
    if ok {
        if let Some(cb) = &req.on_ready {
            cb(req.pending);
        }
    } else if let Some(cb) = &req.on_stale {
        cb(req.pending);
    }
}

impl AcceleratedCaptureBackend for MacOsIoSurfaceCaptureBackend {
    fn name(&self) -> &'static str {
        "mac-iosurface"
    }

    fn submit_paint(&mut self, _paint: &[u8]) -> RenderResult<()> {
        Err(unsupported(
            "submit_accelerated_paint must be used for IOSurface capture",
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

unsafe impl Send for MacOsIoSurfaceCaptureBackend {}

impl Drop for MacOsIoSurfaceCaptureBackend {
    fn drop(&mut self) {
        self.job_tx.take();
        if let Some(handle) = self.readback_handle.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_msl_source_contains_nv12_bt709_kernels() {
        assert!(NV12_METAL_SOURCE.contains("kernel void nv12_convert"));
        assert!(NV12_METAL_SOURCE.contains("0.2126"));
        assert!(NV12_METAL_SOURCE.contains("0.7152"));
        assert!(NV12_METAL_SOURCE.contains("0.0722"));
        assert!(NV12_METAL_SOURCE.contains("access::read"));
        assert!(!NV12_METAL_SOURCE.trim().is_empty());
    }

    #[test]
    fn metal_device_and_pipeline_compile_smoke_or_graceful_skip() {
        if MTLCreateSystemDefaultDevice().is_none() {
            eprintln!(
                "skipping Metal pipeline compile smoke test (no Metal device on this runner)"
            );
            return;
        }
        let backend = MacOsIoSurfaceCaptureBackend::new(1920, 1080, PixelFormat::Nv12, 30)
            .expect("Metal device is present but pipeline initialization failed");
        assert_eq!(backend.name(), "mac-iosurface");
        assert_eq!(backend.width, 1920);
        assert_eq!(backend.height, 1080);
        assert_eq!(backend.pixel_format, PixelFormat::Nv12);
    }
}
