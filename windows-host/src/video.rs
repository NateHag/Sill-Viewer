//! Zero-copy Windows GPU capture (DXGI Desktop Duplication) + D3D11 VideoProcessor (BGRA -> NV12)
//! + Media Foundation Hardware HEVC Encoder MFT (NVIDIA NVENC / AMD AMF / Intel QSV / fallback).

use crate::display::{find_dxgi_output, MonitorInfo};
use crate::wire;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::core::{Interface, GUID, PROPVARIANT, PWSTR, VARIANT};
use windows::Win32::Foundation::{HMODULE, LUID, RECT};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
    ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
    ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView, D3D11_BIND_RENDER_TARGET,
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
    D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource, IDXGISurface, DXGI_ERROR_ACCESS_LOST,
    DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_POINTER_SHAPE_INFO,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME,
};
use windows::Win32::Media::MediaFoundation::{
    ICodecAPI, IMFActivate, IMFDXGIDeviceManager, IMFMediaBuffer, IMFMediaEventGenerator,
    IMFMediaType, IMFSample, IMFShutdown, IMFTransform, MFCreateAttributes,
    MFCreateDXGIDeviceManager, MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFMediaType_Video, MFShutdown, MFStartup, MFTEnum2, MFTEnumEx,
    MFVideoFormat_HEVC, MFVideoFormat_NV12, MFVideoInterlace_Progressive, METransformHaveOutput,
    METransformNeedInput, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_ADAPTER_LUID, MFT_ENUM_FLAG,
    MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_LOCALMFT,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_FRIENDLY_NAME_Attribute,
    MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MF_E_NO_EVENTS_AVAILABLE,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_EVENT_FLAG_NO_WAIT,
    MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
    MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE,
    MFSTARTUP_NOSOCKET, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION,
};
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_MULTITHREADED};

// CodecAPI GUIDs (from codecapi.h)
const CODECAPI_AVENC_COMMON_RATE_CONTROL_MODE: GUID =
    GUID::from_u128(0x1c0608e9_370c_4710_8a58_cb6181c42423);
const CODECAPI_AVENC_COMMON_MEAN_BIT_RATE: GUID =
    GUID::from_u128(0xf7222374_2144_4815_b550_a37f8e12ee52);
const CODECAPI_AVENC_COMMON_MAX_BIT_RATE: GUID =
    GUID::from_u128(0x9651eae4_39b9_4ebf_85ef_d7f444ec7465);
const CODECAPI_AVENC_COMMON_LOW_LATENCY: GUID =
    GUID::from_u128(0x9d3ecd55_89e8_490a_970a_0c9548d5a56e);
const CODECAPI_AVENC_COMMON_QUALITY_VS_SPEED: GUID =
    GUID::from_u128(0x98332df8_03cd_476b_89fa_3f9e442dec9f);
const CODECAPI_AVENC_MPV_DEFAULT_B_PICTURE_COUNT: GUID =
    GUID::from_u128(0x8d390aac_dc5c_4200_b57f_814d04babab2);
const CODECAPI_AVENC_MPV_GOP_SIZE: GUID =
    GUID::from_u128(0x95f31b26_95a4_41aa_9303_246a7fc6eef1);
const CODECAPI_AVENC_VIDEO_FORCE_KEY_FRAME: GUID =
    GUID::from_u128(0x398c1b98_8353_475a_9ef2_8f265d260345);
const CODECAPI_AV_LOW_LATENCY_MODE: GUID =
    GUID::from_u128(0x9c27891a_ed7a_40e1_88e8_b22727a024ee);

// eAVEncCommonRateControlMode_UnconstrainedVBR = 2, CBR = 0
const RATE_CONTROL_UNCONSTRAINED_VBR: u32 = 2;
// eAVEncH265VProfile_Main_420_8 = 1
const HEVC_PROFILE_MAIN_420_8: u32 = 1;

#[derive(Clone, Debug, PartialEq)]
pub struct StreamSpec {
    pub monitor: MonitorInfo,
    pub fps: u32,
    pub bitrate: u64,
    pub scale_half: bool,
    pub prioritize_speed: bool,
    pub cursor_in_video: bool,
    pub test_source: bool,
}

impl StreamSpec {
    pub fn encode_size(&self) -> (u32, u32) {
        let (w, h) = if self.scale_half {
            (self.monitor.width / 2, self.monitor.height / 2)
        } else {
            (self.monitor.width, self.monitor.height)
        };
        (even(w), even(h))
    }
}

fn even(n: u32) -> u32 {
    (n / 2 * 2).max(2)
}

fn pack_u64(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

pub struct PipelineHandle {
    stop: Arc<AtomicBool>,
    keyframe: Arc<AtomicBool>,
    pub frames: Arc<AtomicU64>,
    pub encoder_name: Arc<Mutex<String>>,
    pub software: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl PipelineHandle {
    pub fn start(
        spec: StreamSpec,
        on_au: Arc<dyn Fn(Option<Vec<Vec<u8>>>, Vec<u8>, bool) + Send + Sync>,
        on_failed: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let keyframe = Arc::new(AtomicBool::new(true));
        let frames = Arc::new(AtomicU64::new(0));
        let encoder_name = Arc::new(Mutex::new(String::new()));
        let software = Arc::new(AtomicBool::new(false));

        let stop_t = stop.clone();
        let key_t = keyframe.clone();
        let frames_t = frames.clone();
        let enc_name_t = encoder_name.clone();
        let sw_t = software.clone();

        let thread = std::thread::Builder::new()
            .name("video-pipeline".into())
            .spawn(move || {
                if let Err(e) = run_pipeline(
                    spec,
                    stop_t.clone(),
                    key_t,
                    frames_t,
                    enc_name_t,
                    sw_t,
                    on_au,
                ) {
                    if !stop_t.load(Ordering::Relaxed) {
                        log::error!("video pipeline error: {e}");
                        on_failed(e);
                    }
                }
            })
            .ok();

        Self {
            stop,
            keyframe,
            frames,
            encoder_name,
            software,
            thread,
        }
    }

    pub fn force_keyframe(&self) {
        self.keyframe.store(true, Ordering::SeqCst);
    }

    pub fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for PipelineHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

struct ComMfGuard {
    co_initialized: bool,
}
impl ComMfGuard {
    fn init() -> Result<Self, String> {
        const RPC_E_CHANGED_MODE: i32 = 0x80010106u32 as i32;
        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            let co_initialized = if hr.is_ok() {
                true
            } else if hr.0 == RPC_E_CHANGED_MODE {
                false
            } else {
                return Err(format!("CoInitializeEx failed: {hr:?}"));
            };
            if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) {
                if co_initialized {
                    CoUninitialize();
                }
                return Err(format!("MFStartup failed: {e}"));
            }
            Ok(Self { co_initialized })
        }
    }
}
impl Drop for ComMfGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
            if self.co_initialized {
                CoUninitialize();
            }
        }
    }
}

struct D3D11FlushGuard(ID3D11DeviceContext);
impl Drop for D3D11FlushGuard {
    fn drop(&mut self) {
        unsafe {
            self.0.ClearState();
            self.0.Flush();
        }
    }
}

#[derive(Default)]
struct CursorOverlay {
    shape_data: Vec<u8>,
    shape_info: DXGI_OUTDUPL_POINTER_SHAPE_INFO,
    visible: bool,
    x: i32,
    y: i32,
    staging: Option<(u32, u32, ID3D11Texture2D)>,
    patch: Vec<u8>,
}

impl CursorOverlay {
    fn update(&mut self, dup: &IDXGIOutputDuplication, info: &DXGI_OUTDUPL_FRAME_INFO) {
        if info.LastMouseUpdateTime != 0 {
            self.visible = info.PointerPosition.Visible.as_bool();
            self.x = info.PointerPosition.Position.x;
            self.y = info.PointerPosition.Position.y;
        }
        if info.PointerShapeBufferSize > 0 {
            let needed = info.PointerShapeBufferSize as usize;
            self.shape_data.resize(needed, 0);
            let mut req = 0u32;
            let mut shape_info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
            unsafe {
                if dup
                    .GetFramePointerShape(
                        needed as u32,
                        self.shape_data.as_mut_ptr() as *mut _,
                        &mut req,
                        &mut shape_info,
                    )
                    .is_ok()
                {
                    self.shape_data.truncate(req as usize);
                    self.shape_info = shape_info;
                }
            }
        }
    }

    /// Composite the hardware cursor patch onto `dst_bgra` (copied from `src_bgra`) using a cached staging buffer.
    fn draw_onto(
        &mut self,
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        src_bgra: &ID3D11Texture2D,
        dst_bgra: &ID3D11Texture2D,
        frame_w: u32,
        frame_h: u32,
    ) {
        unsafe {
            ctx.CopyResource(dst_bgra, src_bgra);
        }
        if !self.visible || self.shape_data.is_empty() {
            return;
        }
        let cw = self.shape_info.Width as i32;
        let ch = if self.shape_info.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32 {
            (self.shape_info.Height / 2) as i32
        } else {
            self.shape_info.Height as i32
        };
        if cw <= 0 || ch <= 0 || cw > 256 || ch > 256 {
            return;
        }

        let left = self.x.max(0);
        let top = self.y.max(0);
        let right = (self.x + cw).min(frame_w as i32);
        let bottom = (self.y + ch).min(frame_h as i32);
        let rw = (right - left) as u32;
        let rh = (bottom - top) as u32;
        if rw == 0 || rh == 0 {
            return;
        }

        let need_new_stage = match &self.staging {
            Some((sw, sh, _)) => *sw < rw || *sh < rh,
            None => true,
        };
        if need_new_stage {
            let alloc_w = rw.max(64).min(256);
            let alloc_h = rh.max(64).min(256);
            let stage_desc = D3D11_TEXTURE2D_DESC {
                Width: alloc_w,
                Height: alloc_h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut stage: Option<ID3D11Texture2D> = None;
            unsafe {
                if device.CreateTexture2D(&stage_desc, None, Some(&mut stage)).is_err() {
                    return;
                }
            }
            self.staging = stage.map(|t| (alloc_w, alloc_h, t));
        }
        let Some((_, _, ref stage)) = self.staging else {
            return;
        };
        let src_box = D3D11_BOX {
            left: left as u32,
            top: top as u32,
            front: 0,
            right: right as u32,
            bottom: bottom as u32,
            back: 1,
        };
        unsafe {
            ctx.CopySubresourceRegion(stage, 0, 0, 0, 0, src_bgra, 0, Some(&src_box));
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            if ctx.Map(stage, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).is_err() {
                return;
            }
            let patch_len = (rw * rh * 4) as usize;
            self.patch.resize(patch_len, 0);
            let patch = &mut self.patch[..patch_len];
            let src_ptr = mapped.pData as *const u8;
            for row in 0..rh as usize {
                let s = std::slice::from_raw_parts(
                    src_ptr.add(row * mapped.RowPitch as usize),
                    (rw * 4) as usize,
                );
                patch[row * (rw * 4) as usize..(row + 1) * (rw * 4) as usize].copy_from_slice(s);
            }
            ctx.Unmap(stage, 0);

            let pitch = self.shape_info.Pitch as usize;
            let ty = self.shape_info.Type;
            let ox = left - self.x;
            let oy = top - self.y;

            for py in 0..rh as i32 {
                for px in 0..rw as i32 {
                    let sx = (px + ox) as usize;
                    let sy = (py + oy) as usize;
                    let di = ((py as usize) * (rw as usize) + (px as usize)) * 4;
                    if ty == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32 {
                        let mask_bit = 0x80u8 >> (sx & 7);
                        let and_idx = sy * pitch + (sx >> 3);
                        let xor_idx = (sy + ch as usize) * pitch + (sx >> 3);
                        if xor_idx < self.shape_data.len() && and_idx < self.shape_data.len() {
                            let and_v = (self.shape_data[and_idx] & mask_bit) != 0;
                            let xor_v = (self.shape_data[xor_idx] & mask_bit) != 0;
                            match (and_v, xor_v) {
                                (false, false) => {
                                    patch[di] = 0;
                                    patch[di + 1] = 0;
                                    patch[di + 2] = 0;
                                    patch[di + 3] = 255;
                                }
                                (false, true) => {
                                    patch[di] = 255;
                                    patch[di + 1] = 255;
                                    patch[di + 2] = 255;
                                    patch[di + 3] = 255;
                                }
                                (true, true) => {
                                    patch[di] ^= 255;
                                    patch[di + 1] ^= 255;
                                    patch[di + 2] ^= 255;
                                }
                                (true, false) => {}
                            }
                        }
                    } else if ty == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32 {
                        let si = sy * pitch + sx * 4;
                        if si + 3 < self.shape_data.len() {
                            let a = self.shape_data[si + 3] as u32;
                            if a == 255 {
                                patch[di..di + 4].copy_from_slice(&self.shape_data[si..si + 4]);
                            } else if a > 0 {
                                let inv = 255 - a;
                                patch[di] = ((self.shape_data[si] as u32 * a + patch[di] as u32 * inv) / 255) as u8;
                                patch[di + 1] = ((self.shape_data[si + 1] as u32 * a + patch[di + 1] as u32 * inv) / 255) as u8;
                                patch[di + 2] = ((self.shape_data[si + 2] as u32 * a + patch[di + 2] as u32 * inv) / 255) as u8;
                                patch[di + 3] = 255;
                            }
                        }
                    } else if ty == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32 {
                        let si = sy * pitch + sx * 4;
                        if si + 3 < self.shape_data.len() {
                            let mask = self.shape_data[si + 3];
                            if mask != 0 {
                                patch[di] ^= self.shape_data[si];
                                patch[di + 1] ^= self.shape_data[si + 1];
                                patch[di + 2] ^= self.shape_data[si + 2];
                            } else {
                                patch[di] = self.shape_data[si];
                                patch[di + 1] = self.shape_data[si + 1];
                                patch[di + 2] = self.shape_data[si + 2];
                                patch[di + 3] = 255;
                            }
                        }
                    }
                }
            }

            ctx.UpdateSubresource(dst_bgra, 0, Some(&src_box), patch.as_ptr() as *const _, rw * 4, 0);
        }
    }
}

struct BgraToNv12 {
    vdev: ID3D11VideoDevice,
    vctx: ID3D11VideoContext,
    vproc: ID3D11VideoProcessor,
    venum: ID3D11VideoProcessorEnumerator,
    dst_w: u32,
    dst_h: u32,
    nv12_ring: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    input_views: Vec<(usize, ID3D11VideoProcessorInputView)>,
    staging_nv12: Option<ID3D11Texture2D>,
    ring_idx: usize,
}

impl BgraToNv12 {
    fn new(
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        src_w: u32,
        src_h: u32,
        dst_w: u32,
        dst_h: u32,
        fps: u32,
    ) -> Result<Self, String> {
        unsafe {
            let vdev: ID3D11VideoDevice = device
                .cast()
                .map_err(|e| format!("ID3D11VideoDevice not supported: {e}"))?;
            let vctx: ID3D11VideoContext = ctx
                .cast()
                .map_err(|e| format!("ID3D11VideoContext not supported: {e}"))?;

            let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL { Numerator: fps, Denominator: 1 },
                InputWidth: src_w,
                InputHeight: src_h,
                OutputFrameRate: DXGI_RATIONAL { Numerator: fps, Denominator: 1 },
                OutputWidth: dst_w,
                OutputHeight: dst_h,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            };
            let venum = vdev
                .CreateVideoProcessorEnumerator(&content_desc)
                .map_err(|e| format!("CreateVideoProcessorEnumerator: {e}"))?;
            let vproc = vdev
                .CreateVideoProcessor(&venum, 0)
                .map_err(|e| format!("CreateVideoProcessor: {e}"))?;

            let src_rect = RECT { left: 0, top: 0, right: src_w as i32, bottom: src_h as i32 };
            let dst_rect = RECT { left: 0, top: 0, right: dst_w as i32, bottom: dst_h as i32 };
            vctx.VideoProcessorSetStreamSourceRect(&vproc, 0, true, Some(&src_rect));
            vctx.VideoProcessorSetStreamDestRect(&vproc, 0, true, Some(&dst_rect));
            vctx.VideoProcessorSetOutputTargetRect(&vproc, true, Some(&dst_rect));

            let mut nv12_ring = Vec::with_capacity(4);
            let tex_desc = D3D11_TEXTURE2D_DESC {
                Width: dst_w,
                Height: dst_h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let pov_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: windows::Win32::Graphics::Direct3D11::D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            for _ in 0..4 {
                let mut tex: Option<ID3D11Texture2D> = None;
                device
                    .CreateTexture2D(&tex_desc, None, Some(&mut tex))
                    .map_err(|e| format!("CreateTexture2D NV12: {e}"))?;
                let tex = tex.unwrap();
                let mut pov: Option<ID3D11VideoProcessorOutputView> = None;
                vdev.CreateVideoProcessorOutputView(&tex, &venum, &pov_desc, Some(&mut pov))
                    .map_err(|e| format!("CreateVideoProcessorOutputView: {e}"))?;
                nv12_ring.push((tex, pov.unwrap()));
            }

            Ok(Self {
                vdev,
                vctx,
                vproc,
                venum,
                dst_w,
                dst_h,
                nv12_ring,
                input_views: Vec::with_capacity(2),
                staging_nv12: None,
                ring_idx: 0,
            })
        }
    }

    fn input_view_for(&mut self, src_bgra: &ID3D11Texture2D) -> Result<ID3D11VideoProcessorInputView, String> {
        let key = src_bgra.as_raw() as usize;
        if let Some((_, piv)) = self.input_views.iter().find(|(k, _)| *k == key) {
            return Ok(piv.clone());
        }
        unsafe {
            let piv_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: windows::Win32::Graphics::Direct3D11::D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: 0,
                    },
                },
            };
            let mut piv: Option<ID3D11VideoProcessorInputView> = None;
            self.vdev
                .CreateVideoProcessorInputView(src_bgra, &self.venum, &piv_desc, Some(&mut piv))
                .map_err(|e| format!("CreateVideoProcessorInputView: {e}"))?;
            let piv = piv.unwrap();
            if self.input_views.len() >= 4 {
                self.input_views.remove(0);
            }
            self.input_views.push((key, piv.clone()));
            Ok(piv)
        }
    }

    fn convert(&mut self, src_bgra: &ID3D11Texture2D) -> Result<ID3D11Texture2D, String> {
        unsafe {
            let piv = self.input_view_for(src_bgra)?;

            let (tex, pov) = &self.nv12_ring[self.ring_idx];
            self.ring_idx = (self.ring_idx + 1) % self.nv12_ring.len();

            let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                OutputIndex: 0,
                InputFrameOrField: 0,
                PastFrames: 0,
                FutureFrames: 0,
                ppPastSurfaces: std::ptr::null_mut(),
                pInputSurface: std::mem::ManuallyDrop::new(Some(piv)),
                ppFutureSurfaces: std::ptr::null_mut(),
                ppPastSurfacesRight: std::ptr::null_mut(),
                pInputSurfaceRight: std::mem::ManuallyDrop::new(None),
                ppFutureSurfacesRight: std::ptr::null_mut(),
            }];
            let res = self.vctx.VideoProcessorBlt(&self.vproc, pov, 0, &streams);
            // Always unwrap ManuallyDrop so the COM refcount on pInputSurface is released.
            let _ = std::mem::ManuallyDrop::take(&mut streams[0].pInputSurface);
            let _ = std::mem::ManuallyDrop::take(&mut streams[0].pInputSurfaceRight);
            res.map_err(|e| format!("VideoProcessorBlt: {e}"))?;
            Ok(tex.clone())
        }
    }

    /// Copy GPU NV12 texture to tightly packed CPU NV12 bytes (only used if MFT doesn't accept DXGI surfaces).
    fn download_nv12(
        &mut self,
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        nv12_tex: &ID3D11Texture2D,
    ) -> Result<Vec<u8>, String> {
        unsafe {
            if self.staging_nv12.is_none() {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: self.dst_w,
                    Height: self.dst_h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_NV12,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                let mut st: Option<ID3D11Texture2D> = None;
                device
                    .CreateTexture2D(&desc, None, Some(&mut st))
                    .map_err(|e| format!("CreateTexture2D staging NV12: {e}"))?;
                self.staging_nv12 = st;
            }
            let st = self.staging_nv12.as_ref().unwrap();
            ctx.CopyResource(st, nv12_tex);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(st, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| format!("Map staging NV12: {e}"))?;
            let w = self.dst_w as usize;
            let h = self.dst_h as usize;
            let pitch = mapped.RowPitch as usize;
            let mut out = vec![0u8; w * h * 3 / 2];
            let src = mapped.pData as *const u8;
            for r in 0..h {
                let row = std::slice::from_raw_parts(src.add(r * pitch), w);
                out[r * w..(r + 1) * w].copy_from_slice(row);
            }
            let uv_base = src.add(h * pitch);
            let uv_out_off = w * h;
            for r in 0..(h / 2) {
                let row = std::slice::from_raw_parts(uv_base.add(r * pitch), w);
                out[uv_out_off + r * w..uv_out_off + (r + 1) * w].copy_from_slice(row);
            }
            ctx.Unmap(st, 0);
            Ok(out)
        }
    }
}

impl Drop for BgraToNv12 {
    fn drop(&mut self) {
        self.input_views.clear();
        self.staging_nv12 = None;
        self.nv12_ring.clear();
    }
}

/// RAII wrapper around an activated Media Foundation MFT.
/// Guarantees deterministic COM/D3D11/MF shutdown (`NOTIFY_END_OF_STREAM`, `COMMAND_FLUSH`,
/// `SET_D3D_MANAGER(0)`, `IMFShutdown::Shutdown`, and `IMFActivate::ShutdownObject`) on both
/// setup error paths and normal encoder drop so hardware encoder sessions, threads, handles,
/// and VRAM are never leaked.
struct ActivatedMft {
    activate: IMFActivate,
    mft: Option<IMFTransform>,
    events: Option<IMFMediaEventGenerator>,
    codec_api: Option<ICodecAPI>,
    dxgi_mgr: Option<IMFDXGIDeviceManager>,
    streaming_started: bool,
    d3d_manager_set: bool,
}

impl ActivatedMft {
    fn open(activate: IMFActivate) -> Result<Self, String> {
        let mft: IMFTransform = unsafe {
            activate
                .ActivateObject()
                .map_err(|e| format!("ActivateObject: {e}"))?
        };
        Ok(Self {
            activate,
            mft: Some(mft),
            events: None,
            codec_api: None,
            dxgi_mgr: None,
            streaming_started: false,
            d3d_manager_set: false,
        })
    }

    fn mft(&self) -> &IMFTransform {
        self.mft.as_ref().expect("ActivatedMft already shut down")
    }
}

impl Drop for ActivatedMft {
    fn drop(&mut self) {
        unsafe {
            // Release secondary interfaces before shutting down the MFT itself.
            self.events = None;
            self.codec_api = None;
            if let Some(mft) = self.mft.take() {
                if self.streaming_started {
                    let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
                    let _ = mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                }
                if self.d3d_manager_set {
                    let _ = mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
                }
                if let Ok(sd) = mft.cast::<IMFShutdown>() {
                    let _ = sd.Shutdown();
                }
                drop(mft);
            }
            self.dxgi_mgr = None;
            let _ = self.activate.ShutdownObject();
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AsyncEvent {
    None,
    Other,
    HaveOutput,
}

struct HevcEncoder {
    active: ActivatedMft,
    pub use_dxgi_input: bool,
    pub name: String,
    pub software: bool,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: u32,
    need_input_credits: usize,
    mft_provides_output: bool,
    output_min_size: u32,
    param_sets: Option<Vec<Vec<u8>>>,
    sample_index: i64,
}

fn mft_vendor_id(mft_name: &str) -> Option<u32> {
    let n = mft_name.to_lowercase();
    if n.contains("nvidia") || n.contains("nvenc") {
        Some(0x10DE)
    } else if n.contains("amd") {
        Some(0x1002)
    } else if n.contains("intel") || n.contains("qsv") {
        Some(0x8086)
    } else {
        None
    }
}

/// Decide whether a hardware MFT should be tried for the capture adapter `(target_luid, target_vendor)`.
/// Returns `None` if the MFT belongs to a non-target GPU adapter/vendor so we never create or leak
/// GPU contexts across unrelated discrete GPUs. Returns `Some(same_gpu)` when allowed.
fn hw_mft_matches_target(
    mft_name: &str,
    mft_luid: Option<u64>,
    target_luid: u64,
    target_vendor: u32,
) -> Option<bool> {
    if let Some(ml) = mft_luid {
        if ml != target_luid {
            return None;
        }
        return Some(true);
    }
    let mft_vendor = mft_vendor_id(mft_name);
    match (target_vendor, mft_vendor) {
        (0x10DE | 0x1002 | 0x8086, Some(mv)) if mv == target_vendor => Some(true),
        (0x10DE | 0x1002 | 0x8086, Some(_)) => None, // Different GPU vendor: do not touch non-target GPU
        (0x10DE | 0x1002 | 0x8086, None) => Some(false), // Generic HW MFT without vendor tag
        // Virtual/unknown display adapter (e.g., Parsec VDD / Basic Render): skip foreign vendor HW MFTs
        // unless LUID matched above, and fall back cleanly to software MFTs without cross-GPU leaks.
        (_, Some(_)) => None,
        (_, None) => Some(false),
    }
}

/// Enumerate MFT activation objects and transfer ownership of every `IMFActivate` out of the
/// CoTaskMem array before freeing it (preventing COM refcount leaks).
fn enum_mft_activates(
    flags: MFT_ENUM_FLAG,
    out_info: &MFT_REGISTER_TYPE_INFO,
    adapter_luid: Option<u64>,
) -> Vec<IMFActivate> {
    let mut result = Vec::new();
    unsafe {
        let mut pp_activate: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;

        let ok = if let Some(luid) = adapter_luid {
            let mut attrs = None;
            if MFCreateAttributes(&mut attrs, 1).is_ok() {
                if let Some(a) = attrs {
                    let _ = a.SetUINT64(&MFT_ENUM_ADAPTER_LUID, luid);
                    MFTEnum2(
                        MFT_CATEGORY_VIDEO_ENCODER,
                        flags,
                        None,
                        Some(out_info),
                        &a,
                        &mut pp_activate,
                        &mut count,
                    )
                    .is_ok()
                } else {
                    false
                }
            } else {
                false
            }
        } else {
            false
        };

        let ok = if ok {
            true
        } else {
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                flags,
                None,
                Some(out_info),
                &mut pp_activate,
                &mut count,
            )
            .is_ok()
        };

        if ok && !pp_activate.is_null() {
            if count > 0 {
                let slice = std::slice::from_raw_parts_mut(pp_activate, count as usize);
                result.reserve(count as usize);
                for item in slice.iter_mut() {
                    if let Some(act) = item.take() {
                        result.push(act);
                    }
                }
            }
            CoTaskMemFree(Some(pp_activate as *const _));
        }
    }
    result
}

impl HevcEncoder {
    fn create(
        device: &ID3D11Device,
        adapter_luid: LUID,
        vendor_id: u32,
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u64,
        prioritize_speed: bool,
    ) -> Result<Self, String> {
        let bitrate_bps = ((bitrate as f64 * fps as f64 / 60.0) as u64).clamp(1_000_000, 200_000_000) as u32;
        let out_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_HEVC,
        };

        let mut candidates: Vec<(bool, bool, String, IMFActivate)> = Vec::new();
        let target_luid = pack_u64(adapter_luid.HighPart as u32, adapter_luid.LowPart);

        // Pass 1: Hardware MFTs only (do NOT OR SYNCMFT/ASYNCMFT here, otherwise software MFTs get
        // mixed into the hardware pass). Filter strictly to the target GPU adapter/vendor.
        let hw_acts = enum_mft_activates(
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            &out_info,
            Some(target_luid),
        );
        for act in hw_acts {
            let name = activate_friendly_name(&act);
            let mft_luid = unsafe { act.GetUINT64(&MFT_ENUM_ADAPTER_LUID).ok() };
            let Some(same_gpu) = hw_mft_matches_target(&name, mft_luid, target_luid, vendor_id) else {
                log::debug!(
                    "skipping non-target GPU HEVC MFT \"{}\" (mft_luid={:?}, target_vendor=0x{:04X})",
                    name,
                    mft_luid,
                    vendor_id
                );
                continue;
            };
            if !candidates.iter().any(|(hw, _, n, _)| *hw && n == &name) {
                candidates.push((true, same_gpu, name, act));
            }
        }

        // Pass 2: Software/local MFT fallback (no MFT_ENUM_FLAG_HARDWARE).
        let sw_acts = enum_mft_activates(
            MFT_ENUM_FLAG_SYNCMFT
                | MFT_ENUM_FLAG_ASYNCMFT
                | MFT_ENUM_FLAG_LOCALMFT
                | MFT_ENUM_FLAG_SORTANDFILTER,
            &out_info,
            None,
        );
        for act in sw_acts {
            let name = activate_friendly_name(&act);
            if mft_vendor_id(&name).is_some() {
                continue;
            }
            if !candidates.iter().any(|(_, _, n, _)| n == &name) {
                candidates.push((false, false, name, act));
            }
        }

        // Priority: (hardware + same GPU) > (generic hardware) > (software)
        candidates.sort_by_key(|(is_hw, same_gpu, _, _)| match (*is_hw, *same_gpu) {
            (true, true) => 0,
            (true, false) => 1,
            (false, _) => 2,
        });

        let mut errors = Vec::new();
        for (is_hw, same_gpu, name, act) in candidates {
            // Try zero-copy DXGI first when on the same GPU; if that fails, retry with CPU NV12 on the same MFT.
            let attempts: &[bool] = if same_gpu { &[true, false] } else { &[false] };
            for &try_dxgi in attempts {
                log::info!(
                    "trying HEVC MFT: \"{}\" (hw={}, same_gpu={}, try_dxgi={})",
                    name,
                    is_hw,
                    same_gpu,
                    try_dxgi
                );
                match Self::try_open(
                    act.clone(),
                    name.clone(),
                    !is_hw,
                    try_dxgi,
                    device,
                    width,
                    height,
                    fps,
                    bitrate_bps,
                    prioritize_speed,
                ) {
                    Ok(enc) => {
                        log::info!(
                            "using HEVC encoder \"{}\" ({}x{} @ {} fps, {} kbps, dxgi={})",
                            enc.name,
                            width,
                            height,
                            fps,
                            bitrate_bps / 1000,
                            enc.use_dxgi_input
                        );
                        return Ok(enc);
                    }
                    Err(e) => {
                        log::warn!("HEVC MFT \"{name}\" (dxgi={try_dxgi}) failed: {e}");
                        errors.push(format!("{name}: {e}"));
                    }
                }
            }
        }

        Err(format!(
            "no working Media Foundation HEVC encoder found: {}",
            if errors.is_empty() {
                "none registered".into()
            } else {
                errors.join("; ")
            }
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn try_open(
        act: IMFActivate,
        name: String,
        software: bool,
        same_gpu: bool,
        device: &ID3D11Device,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        prioritize_speed: bool,
    ) -> Result<Self, String> {
        unsafe {
            let mut active = ActivatedMft::open(act)?;

            let mut is_async = false;
            if let Ok(attrs) = active.mft().GetAttributes() {
                if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                    is_async = true;
                    attrs
                        .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
                        .map_err(|e| format!("unlock async MFT: {e}"))?;
                }
            }

            let mut use_dxgi_input = false;
            if same_gpu && !software {
                let mut token = 0u32;
                let mut mgr: Option<IMFDXGIDeviceManager> = None;
                if MFCreateDXGIDeviceManager(&mut token, &mut mgr).is_ok() {
                    if let Some(m) = mgr {
                        if m.ResetDevice(device, token).is_ok() {
                            let raw_ptr = m.as_raw() as usize;
                            if active.mft().ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, raw_ptr).is_ok() {
                                use_dxgi_input = true;
                                active.d3d_manager_set = true;
                                active.dxgi_mgr = Some(m);
                            }
                        }
                    }
                }
            }

            active.codec_api = active.mft().cast().ok();
            if let Some(ref api) = active.codec_api {
                configure_codec_api(api, bitrate_bps, fps, prioritize_speed);
            }

            // Set OUTPUT type first (HEVC Main 8-bit 4:2:0)
            let out_type = make_hevc_output_type(width, height, fps, bitrate_bps)?;
            active
                .mft()
                .SetOutputType(0, &out_type, 0)
                .map_err(|e| format!("SetOutputType(HEVC): {e}"))?;

            // Set INPUT type second (NV12)
            let in_type = find_or_make_nv12_input_type(active.mft(), width, height, fps)?;
            active
                .mft()
                .SetInputType(0, &in_type, 0)
                .map_err(|e| format!("SetInputType(NV12): {e}"))?;

            // Re-apply low-latency CodecAPI settings after media types (some MFTs require this)
            if let Some(ref api) = active.codec_api {
                configure_codec_api(api, bitrate_bps, fps, prioritize_speed);
            }

            let stream_info = active.mft().GetOutputStreamInfo(0).unwrap_or_default();
            let provides = (stream_info.dwFlags
                & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32
                    | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32))
                != 0;
            let min_size = stream_info.cbSize.max(512 * 1024);

            active
                .mft()
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(|e| format!("NOTIFY_BEGIN_STREAMING: {e}"))?;
            active.streaming_started = true;
            active
                .mft()
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(|e| format!("NOTIFY_START_OF_STREAM: {e}"))?;

            if is_async {
                active.events = Some(
                    active
                        .mft()
                        .cast::<IMFMediaEventGenerator>()
                        .map_err(|e| format!("QI IMFMediaEventGenerator: {e}"))?,
                );
            }

            Ok(Self {
                active,
                use_dxgi_input,
                name,
                software,
                width,
                height,
                fps,
                bitrate_bps,
                need_input_credits: 0,
                mft_provides_output: provides,
                output_min_size: min_size,
                param_sets: None,
                sample_index: 0,
            })
        }
    }

    fn encode_gpu(
        &mut self,
        nv12_tex: &ID3D11Texture2D,
        force_key: bool,
        stop: &AtomicBool,
        on_au: &dyn Fn(Option<Vec<Vec<u8>>>, Vec<u8>, bool),
    ) -> Result<(), String> {
        let sample = unsafe {
            let surf: IDXGISurface = nv12_tex
                .cast()
                .map_err(|e| format!("QI IDXGISurface: {e}"))?;
            let buf: IMFMediaBuffer = MFCreateDXGISurfaceBuffer(
                &ID3D11Texture2D::IID,
                &surf,
                0,
                false,
            )
            .map_err(|e| format!("MFCreateDXGISurfaceBuffer: {e}"))?;
            let sample = MFCreateSample().map_err(|e| format!("MFCreateSample: {e}"))?;
            sample.AddBuffer(&buf).map_err(|e| format!("AddBuffer: {e}"))?;
            let dur = 10_000_000i64 / self.fps.max(1) as i64;
            let _ = sample.SetSampleTime(self.sample_index * dur);
            let _ = sample.SetSampleDuration(dur);
            self.sample_index += 1;
            sample
        };
        self.submit_sample(&sample, force_key, stop, on_au)
    }

    fn encode_cpu(
        &mut self,
        nv12_bytes: &[u8],
        force_key: bool,
        stop: &AtomicBool,
        on_au: &dyn Fn(Option<Vec<Vec<u8>>>, Vec<u8>, bool),
    ) -> Result<(), String> {
        let sample = unsafe {
            let buf = MFCreateMemoryBuffer(nv12_bytes.len() as u32)
                .map_err(|e| format!("MFCreateMemoryBuffer: {e}"))?;
            let mut ptr = std::ptr::null_mut();
            buf.Lock(&mut ptr, None, None)
                .map_err(|e| format!("Buffer Lock: {e}"))?;
            std::ptr::copy_nonoverlapping(nv12_bytes.as_ptr(), ptr, nv12_bytes.len());
            let _ = buf.Unlock();
            let _ = buf.SetCurrentLength(nv12_bytes.len() as u32);
            let sample = MFCreateSample().map_err(|e| format!("MFCreateSample: {e}"))?;
            sample.AddBuffer(&buf).map_err(|e| format!("AddBuffer: {e}"))?;
            let dur = 10_000_000i64 / self.fps.max(1) as i64;
            let _ = sample.SetSampleTime(self.sample_index * dur);
            let _ = sample.SetSampleDuration(dur);
            self.sample_index += 1;
            sample
        };
        self.submit_sample(&sample, force_key, stop, on_au)
    }

    fn submit_sample(
        &mut self,
        sample: &IMFSample,
        force_key: bool,
        stop: &AtomicBool,
        on_au: &dyn Fn(Option<Vec<Vec<u8>>>, Vec<u8>, bool),
    ) -> Result<(), String> {
        if self.active.events.is_some() {
            // Async MFT path
            self.drain_async_events(on_au)?;
            let deadline = Instant::now() + Duration::from_millis(500);
            while self.need_input_credits == 0 {
                if stop.load(Ordering::Relaxed) {
                    return Ok(());
                }
                if Instant::now() >= deadline {
                    return Err("timed out waiting for METransformNeedInput".into());
                }
                if matches!(self.poll_one_async_event(on_au)?, AsyncEvent::None) {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            self.need_input_credits -= 1;

            if force_key {
                self.trigger_force_keyframe();
            }
            unsafe {
                self.active
                    .mft()
                    .ProcessInput(0, sample, 0)
                    .map_err(|e| format!("ProcessInput(async): {e}"))?;
            }

            // Wait briefly for the encoded output (low-latency NVENC/AMF: typically 2-5 ms).
            // Keep waiting past METransformNeedInput so a frame submitted right before the screen
            // goes still isn't stranded in the MFT's output queue until the next keepalive tick.
            let out_deadline = Instant::now() + Duration::from_millis(50);
            while Instant::now() < out_deadline && !stop.load(Ordering::Relaxed) {
                match self.poll_one_async_event(on_au)? {
                    AsyncEvent::HaveOutput => {
                        self.drain_async_events(on_au)?;
                        break;
                    }
                    AsyncEvent::Other => {
                        // Consumed METransformNeedInput or another event; keep polling for HaveOutput.
                    }
                    AsyncEvent::None => {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
            }
            Ok(())
        } else {
            // Sync MFT path
            if force_key {
                self.trigger_force_keyframe();
            }
            unsafe {
                self.active
                    .mft()
                    .ProcessInput(0, sample, 0)
                    .map_err(|e| format!("ProcessInput(sync): {e}"))?;
            }
            loop {
                match self.pull_output(on_au) {
                    Ok(true) => continue,
                    Ok(false) => break,
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        }
    }

    fn trigger_force_keyframe(&self) {
        if let Some(ref api) = self.active.codec_api {
            let v = VARIANT::from(1u32);
            unsafe {
                let _ = api.SetValue(&CODECAPI_AVENC_VIDEO_FORCE_KEY_FRAME, &v);
            }
        }
    }

    fn drain_async_events(
        &mut self,
        on_au: &dyn Fn(Option<Vec<Vec<u8>>>, Vec<u8>, bool),
    ) -> Result<(), String> {
        while !matches!(self.poll_one_async_event(on_au)?, AsyncEvent::None) {}
        Ok(())
    }

    fn poll_one_async_event(
        &mut self,
        on_au: &dyn Fn(Option<Vec<Vec<u8>>>, Vec<u8>, bool),
    ) -> Result<AsyncEvent, String> {
        let Some(ref gen) = self.active.events else { return Ok(AsyncEvent::None) };
        let ev = unsafe {
            match gen.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                Ok(e) => e,
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(AsyncEvent::None),
                Err(e) => return Err(format!("GetEvent: {e}")),
            }
        };
        let ev_type = unsafe { ev.GetType().map_err(|e| format!("Event::GetType: {e}"))? };
        if ev_type == METransformNeedInput.0 as u32 {
            self.need_input_credits += 1;
            Ok(AsyncEvent::Other)
        } else if ev_type == METransformHaveOutput.0 as u32 {
            let _ = self.pull_output(on_au)?;
            Ok(AsyncEvent::HaveOutput)
        } else {
            Ok(AsyncEvent::Other)
        }
    }

    fn pull_output(
        &mut self,
        on_au: &dyn Fn(Option<Vec<Vec<u8>>>, Vec<u8>, bool),
    ) -> Result<bool, String> {
        unsafe {
            let provided_sample = if !self.mft_provides_output {
                let s = MFCreateSample().map_err(|e| format!("MFCreateSample out: {e}"))?;
                let b = MFCreateMemoryBuffer(self.output_min_size)
                    .map_err(|e| format!("MFCreateMemoryBuffer out: {e}"))?;
                s.AddBuffer(&b).map_err(|e| format!("AddBuffer out: {e}"))?;
                Some(s)
            } else {
                None
            };

            let mut out_buf = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: std::mem::ManuallyDrop::new(provided_sample),
                dwStatus: 0,
                pEvents: std::mem::ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let res = self.active.mft().ProcessOutput(0, &mut out_buf, &mut status);

            // Always release COM pointers from ManuallyDrop without leaking refs
            let [buf0] = out_buf;
            let out_sample = std::mem::ManuallyDrop::into_inner(buf0.pSample);
            let _out_events = std::mem::ManuallyDrop::into_inner(buf0.pEvents);

            match res {
                Ok(()) => {
                    if let Some(sample) = out_sample {
                        if let Ok(buf) = sample.ConvertToContiguousBuffer() {
                            let mut ptr = std::ptr::null_mut();
                            let mut cur_len = 0u32;
                            if buf.Lock(&mut ptr, None, Some(&mut cur_len)).is_ok() {
                                let slice = std::slice::from_raw_parts(ptr, cur_len as usize);
                                let (ps, au, key) = wire::annexb_to_au(slice);
                                let _ = buf.Unlock();
                                if let Some(sets) = ps {
                                    self.param_sets = Some(sets);
                                }
                                if !au.is_empty() {
                                    let send_ps = if key { self.param_sets.clone() } else { None };
                                    on_au(send_ps, au, key);
                                }
                            }
                        }
                    }
                    Ok(true)
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(false),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    log::info!("MFT stream change: renegotiating output type");
                    if let Ok(nt) = self.active.mft().GetOutputAvailableType(0, 0) {
                        let _ = self.active.mft().SetOutputType(0, &nt, 0);
                    } else if let Ok(nt) = make_hevc_output_type(self.width, self.height, self.fps, self.bitrate_bps) {
                        let _ = self.active.mft().SetOutputType(0, &nt, 0);
                    }
                    if let Ok(info) = self.active.mft().GetOutputStreamInfo(0) {
                        self.mft_provides_output = (info.dwFlags
                            & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32
                                | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32))
                            != 0;
                        self.output_min_size = info.cbSize.max(512 * 1024);
                    }
                    Ok(false)
                }
                Err(e) => Err(format!("ProcessOutput: {e}")),
            }
        }
    }
}

fn activate_friendly_name(act: &IMFActivate) -> String {
    unsafe {
        let mut pwstr = PWSTR::null();
        let mut len = 0u32;
        if act
            .GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut pwstr, &mut len)
            .is_ok()
            && !pwstr.is_null()
        {
            let s = pwstr.to_string().unwrap_or_default();
            CoTaskMemFree(Some(pwstr.as_ptr() as *const _));
            return s;
        }
    }
    "HEVC MFT".into()
}

fn configure_codec_api(api: &ICodecAPI, bitrate_bps: u32, fps: u32, prioritize_speed: bool) {
    unsafe {
        let _ = api.SetValue(&CODECAPI_AVENC_COMMON_RATE_CONTROL_MODE, &VARIANT::from(RATE_CONTROL_UNCONSTRAINED_VBR));
        let _ = api.SetValue(&CODECAPI_AVENC_COMMON_MEAN_BIT_RATE, &VARIANT::from(bitrate_bps));
        let _ = api.SetValue(&CODECAPI_AVENC_COMMON_MAX_BIT_RATE, &VARIANT::from(bitrate_bps.saturating_mul(2)));
        let _ = api.SetValue(&CODECAPI_AVENC_COMMON_LOW_LATENCY, &VARIANT::from(true));
        let _ = api.SetValue(&CODECAPI_AV_LOW_LATENCY_MODE, &VARIANT::from(true));
        let _ = api.SetValue(&CODECAPI_AVENC_MPV_DEFAULT_B_PICTURE_COUNT, &VARIANT::from(0u32));
        let _ = api.SetValue(&CODECAPI_AVENC_MPV_GOP_SIZE, &VARIANT::from(fps * 4));
        let qvs = if prioritize_speed { 0u32 } else { 50u32 };
        let _ = api.SetValue(&CODECAPI_AVENC_COMMON_QUALITY_VS_SPEED, &VARIANT::from(qvs));
    }
}

fn make_hevc_output_type(width: u32, height: u32, fps: u32, bitrate_bps: u32) -> Result<IMFMediaType, String> {
    unsafe {
        let mt = MFCreateMediaType().map_err(|e| format!("MFCreateMediaType: {e}"))?;
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| e.to_string())?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_HEVC)
            .map_err(|e| e.to_string())?;
        mt.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_bps)
            .map_err(|e| e.to_string())?;
        mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .map_err(|e| e.to_string())?;
        mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width, height))
            .map_err(|e| e.to_string())?;
        mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1))
            .map_err(|e| e.to_string())?;
        mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))
            .map_err(|e| e.to_string())?;
        let _ = mt.SetUINT32(&MF_MT_MPEG2_PROFILE, HEVC_PROFILE_MAIN_420_8);
        Ok(mt)
    }
}

fn find_or_make_nv12_input_type(
    mft: &IMFTransform,
    width: u32,
    height: u32,
    fps: u32,
) -> Result<IMFMediaType, String> {
    unsafe {
        for idx in 0..16u32 {
            let Ok(mt) = mft.GetInputAvailableType(0, idx) else { break };
            if mt.GetGUID(&MF_MT_SUBTYPE).ok() == Some(MFVideoFormat_NV12) {
                let _ = mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width, height));
                let _ = mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1));
                let _ = mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32);
                let _ = mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1));
                return Ok(mt);
            }
        }
        let mt = MFCreateMediaType().map_err(|e| format!("MFCreateMediaType NV12: {e}"))?;
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| e.to_string())?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
            .map_err(|e| e.to_string())?;
        mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .map_err(|e| e.to_string())?;
        mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width, height))
            .map_err(|e| e.to_string())?;
        mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1))
            .map_err(|e| e.to_string())?;
        mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))
            .map_err(|e| e.to_string())?;
        Ok(mt)
    }
}

fn create_bgra_texture(device: &ID3D11Device, w: u32, h: u32) -> Result<ID3D11Texture2D, String> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut tex: Option<ID3D11Texture2D> = None;
    unsafe {
        device
            .CreateTexture2D(&desc, None, Some(&mut tex))
            .map_err(|e| format!("CreateTexture2D BGRA: {e}"))?;
    }
    Ok(tex.unwrap())
}

fn run_pipeline(
    spec: StreamSpec,
    stop: Arc<AtomicBool>,
    keyframe: Arc<AtomicBool>,
    frames: Arc<AtomicU64>,
    encoder_name: Arc<Mutex<String>>,
    software: Arc<AtomicBool>,
    on_au: Arc<dyn Fn(Option<Vec<Vec<u8>>>, Vec<u8>, bool) + Send + Sync>,
) -> Result<(), String> {
    let _guard = ComMfGuard::init()?;

    // Attach this windowless capture thread to the current active input desktop (Default or Winlogon
    // lock screen / UAC). Succeeds on Winlogon when running via the LocalSystem Windows Service.
    if !spec.test_source {
        if let Err(e) = crate::service::attach_input_desktop() {
            log::debug!("attach_input_desktop before capture: {e}");
        }
    }

    let (adapter, output, luid) = find_dxgi_output(&spec.monitor.device_name)?;
    let vendor_id = unsafe { adapter.GetDesc1().map(|d| d.VendorId).unwrap_or(0) };
    let (device, ctx) = unsafe {
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut dev: Option<ID3D11Device> = None;
        let mut ctx: Option<ID3D11DeviceContext> = None;
        D3D11CreateDevice(
            &adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut dev),
            None,
            Some(&mut ctx),
        )
        .map_err(|e| format!("D3D11CreateDevice: {e}"))?;
        let dev = dev.unwrap();
        let ctx = ctx.unwrap();
        if let Ok(mt) = dev.cast::<ID3D11Multithread>() {
            let _ = mt.SetMultithreadProtected(true);
        }
        (dev, ctx)
    };
    // Flush deferred D3D11 destruction AFTER converter/encoder/textures/dup drop, BEFORE device drops.
    let _d3d_flush = D3D11FlushGuard(ctx.clone());

    // Acquire DXGI Desktop Duplication BEFORE initializing Media Foundation encoders so that
    // lock-screen / UAC / access-denied / display-off failures never allocate encoder sessions.
    let mut capture_dup: Option<(IDXGIOutput1, IDXGIOutputDuplication)> = if !spec.test_source {
        let output1: IDXGIOutput1 = output
            .cast()
            .map_err(|e| format!("QI IDXGIOutput1: {e}"))?;
        let dup = unsafe {
            output1
                .DuplicateOutput(&device)
                .map_err(|e| format!("DuplicateOutput({}): {e}", spec.monitor.device_name))?
        };
        Some((output1, dup))
    } else {
        None
    };

    let src_w = spec.monitor.width;
    let src_h = spec.monitor.height;
    let (enc_w, enc_h) = spec.encode_size();

    let mut converter = BgraToNv12::new(&device, &ctx, src_w, src_h, enc_w, enc_h, spec.fps)?;
    let mut encoder = HevcEncoder::create(
        &device,
        luid,
        vendor_id,
        enc_w,
        enc_h,
        spec.fps,
        spec.bitrate,
        spec.prioritize_speed,
    )?;

    *encoder_name.lock().unwrap() = encoder.name.clone();
    software.store(encoder.software, Ordering::Relaxed);

    let desktop_clean = create_bgra_texture(&device, src_w, src_h)?;
    let frame_period = Duration::from_secs_f64(1.0 / spec.fps.max(1) as f64);

    let frames_cb = frames.clone();
    let emit = |ps: Option<Vec<Vec<u8>>>, au: Vec<u8>, key: bool| {
        frames_cb.fetch_add(1, Ordering::Relaxed);
        on_au(ps, au, key);
    };

    if spec.test_source {
        // Synthetic animated BGRA pattern uploaded to the real GPU texture -> D3D11 VideoProcessor -> HW HEVC MFT.
        let mut pattern = vec![0u8; (src_w * src_h * 4) as usize];
        let mut tick = 0u32;
        while !stop.load(Ordering::Relaxed) {
            let start = Instant::now();
            let bar_x = ((tick * 16) % src_w) as usize;
            for y in 0..src_h as usize {
                let row = &mut pattern[y * (src_w as usize) * 4..(y + 1) * (src_w as usize) * 4];
                let g = ((y * 255) / src_h.max(1) as usize) as u8;
                for x in 0..src_w as usize {
                    let i = x * 4;
                    let on_bar = x.abs_diff(bar_x) < 24;
                    row[i] = if on_bar { 255 } else { ((x * 255) / src_w.max(1) as usize) as u8 };
                    row[i + 1] = if on_bar { 255 } else { g };
                    row[i + 2] = if on_bar { 255 } else { 40 };
                    row[i + 3] = 255;
                }
            }
            unsafe {
                ctx.UpdateSubresource(&desktop_clean, 0, None, pattern.as_ptr() as *const _, src_w * 4, 0);
            }
            let force_key = keyframe.swap(false, Ordering::SeqCst);
            let nv12_tex = converter.convert(&desktop_clean)?;
            if encoder.use_dxgi_input {
                encoder.encode_gpu(&nv12_tex, force_key, &stop, &emit)?;
            } else {
                let bytes = converter.download_nv12(&device, &ctx, &nv12_tex)?;
                encoder.encode_cpu(&bytes, force_key, &stop, &emit)?;
            }
            tick = tick.wrapping_add(1);
            let elapsed = start.elapsed();
            if elapsed < frame_period {
                std::thread::sleep(frame_period - elapsed);
            }
        }
        return Ok(());
    }

    let (output1, mut dup) = capture_dup.take().unwrap();

    let desktop_composited = create_bgra_texture(&device, src_w, src_h)?;
    let mut has_frame = false;
    let mut cursor = CursorOverlay::default();

    let keepalive_period = Duration::from_secs(1);
    let mut last_encode = Instant::now() - keepalive_period;
    let mut next_tick = Instant::now();
    let mut pending_dirty = false;

    while !stop.load(Ordering::Relaxed) {
        let now_before = Instant::now();
        let wait_ms = if !has_frame {
            100
        } else if pending_dirty {
            // Coalesce high-refresh presents (e.g. 144/164 Hz) until the next target FPS slot.
            // If we're already at or past next_tick, do a non-blocking peek (0 ms) for any fresher
            // frame and then encode immediately.
            let rem = next_tick.saturating_duration_since(now_before);
            if rem.is_zero() {
                0
            } else {
                rem.as_millis().clamp(1, 50) as u32
            }
        } else {
            50
        };

        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        let acquire = unsafe { dup.AcquireNextFrame(wait_ms, &mut frame_info, &mut resource) };

        match acquire {
            Ok(()) => {
                if spec.cursor_in_video {
                    cursor.update(&dup, &frame_info);
                }
                if frame_info.LastPresentTime != 0 || !has_frame {
                    if let Some(res) = resource {
                        if let Ok(tex) = res.cast::<ID3D11Texture2D>() {
                            unsafe {
                                ctx.CopyResource(&desktop_clean, &tex);
                            }
                            has_frame = true;
                            pending_dirty = true;
                        }
                    }
                } else if spec.cursor_in_video && frame_info.LastMouseUpdateTime != 0 && has_frame {
                    pending_dirty = true;
                }
                unsafe {
                    let _ = dup.ReleaseFrame();
                }
            }
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                // Screen is still (or we waited cleanly until next_tick).
            }
            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                log::info!("DXGI Desktop Duplication access lost (lock screen / UAC / mode change); switching desktop and reinitializing");
                drop(dup);
                std::thread::sleep(Duration::from_millis(150));
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                if let Err(de) = crate::service::attach_input_desktop() {
                    log::debug!("attach_input_desktop after access lost: {de}");
                }
                // Re-query DXGI output on the newly attached desktop; if DuplicateOutput still fails,
                // return Err so the host restarts the full D3D11 capture context cleanly.
                let fresh_out = find_dxgi_output(&spec.monitor.device_name)
                    .ok()
                    .and_then(|(_, o, _)| o.cast::<IDXGIOutput1>().ok());
                let target_out = fresh_out.as_ref().unwrap_or(&output1);
                match unsafe { target_out.DuplicateOutput(&device) } {
                    Ok(new_dup) => {
                        dup = new_dup;
                        pending_dirty = false;
                        keyframe.store(true, Ordering::SeqCst);
                        continue;
                    }
                    Err(err) => return Err(format!("DuplicateOutput recreate failed: {err}")),
                }
            }
            Err(e) => return Err(format!("AcquireNextFrame: {e}")),
        }

        let now = Instant::now();
        let force_key = keyframe.load(Ordering::SeqCst);
        let need_keepalive = has_frame && now.saturating_duration_since(last_encode) >= keepalive_period;
        let dirty_due = pending_dirty && now >= next_tick;

        if has_frame && (dirty_due || force_key || need_keepalive) {
            if force_key {
                keyframe.store(false, Ordering::SeqCst);
            }
            pending_dirty = false;
            let src_tex = if spec.cursor_in_video {
                cursor.draw_onto(&device, &ctx, &desktop_clean, &desktop_composited, src_w, src_h);
                &desktop_composited
            } else {
                &desktop_clean
            };

            let nv12_tex = converter.convert(src_tex)?;
            if encoder.use_dxgi_input {
                encoder.encode_gpu(&nv12_tex, force_key, &stop, &emit)?;
            } else {
                let bytes = converter.download_nv12(&device, &ctx, &nv12_tex)?;
                encoder.encode_cpu(&bytes, force_key, &stop, &emit)?;
            }
            last_encode = Instant::now();
            next_tick = last_encode + frame_period;
        } else if !pending_dirty && now >= next_tick {
            // Keep next_tick at `now` while idle so the very next screen change encodes with 0 wait.
            next_tick = now;
        }
    }

    Ok(())
}

/// Silence unused import warning for PROPVARIANT if not directly referenced.
#[allow(dead_code)]
fn _keep_imports(_: PROPVARIANT) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display::enumerate_monitors;
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};

    fn process_handle_count() -> u32 {
        let mut count = 0u32;
        unsafe {
            let _ = GetProcessHandleCount(GetCurrentProcess(), &mut count);
        }
        count
    }

    #[test]
    fn hw_mft_target_filtering_avoids_cross_gpu() {
        const NVIDIA: u32 = 0x10DE;
        const AMD: u32 = 0x1002;
        const INTEL: u32 = 0x8086;
        const PARSEC_VIRTUAL: u32 = 0x1414;

        // Target NVIDIA: allow NVIDIA, skip AMD and Intel
        assert_eq!(hw_mft_matches_target("NVIDIA HEVC Encoder MFT", None, 0x100, NVIDIA), Some(true));
        assert_eq!(hw_mft_matches_target("AMDh265Encoder", None, 0x100, NVIDIA), None);
        assert_eq!(hw_mft_matches_target("Intel Quick Sync Video H.265 Encoder MFT", None, 0x100, NVIDIA), None);

        // Target AMD: allow AMD, skip NVIDIA
        assert_eq!(hw_mft_matches_target("AMDh265Encoder", None, 0x200, AMD), Some(true));
        assert_eq!(hw_mft_matches_target("NVIDIA HEVC Encoder MFT", None, 0x200, AMD), None);

        // Target Intel: allow Intel, skip NVIDIA and AMD
        assert_eq!(hw_mft_matches_target("Intel QSV HEVC", None, 0x300, INTEL), Some(true));
        assert_eq!(hw_mft_matches_target("AMDh265Encoder", None, 0x300, INTEL), None);

        // Explicit LUID takes precedence
        assert_eq!(hw_mft_matches_target("NVIDIA HEVC Encoder MFT", Some(0x100), 0x100, NVIDIA), Some(true));
        assert_eq!(hw_mft_matches_target("NVIDIA HEVC Encoder MFT", Some(0x999), 0x100, NVIDIA), None);

        // Virtual/unknown adapter: do not activate unrelated discrete GPU MFTs
        assert_eq!(hw_mft_matches_target("NVIDIA HEVC Encoder MFT", None, 0x400, PARSEC_VIRTUAL), None);
        assert_eq!(hw_mft_matches_target("AMDh265Encoder", None, 0x400, PARSEC_VIRTUAL), None);
    }

    /// Probe the current COM refcount of a COM interface without changing it.
    unsafe fn com_refcount<T: Interface>(obj: &T) -> u32 {
        let raw = obj.as_raw();
        let vtbl = *(raw as *const *const unsafe extern "system" fn(*mut core::ffi::c_void) -> u32);
        let _ = (*vtbl.add(1))(raw); // AddRef
        (*vtbl.add(2))(raw) // Release -> returns remaining refcount
    }

    #[test]
    fn bgra_to_nv12_and_encoder_no_com_or_handle_leak() {
        let _ = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).try_init();
        let mons = enumerate_monitors();
        let Some(mon) = mons.iter().find(|m| m.primary).or_else(|| mons.first()).cloned() else {
            return;
        };
        let _guard = ComMfGuard::init().expect("ComMfGuard::init");

        // 1. Verify BgraToNv12::convert leaks 0 handles over 300 frames and drops ID3D11Device refcount to 1.
        {
            let (adapter, _output, _luid) = find_dxgi_output(&mon.device_name).expect("find_dxgi_output");
            let (device, ctx) = unsafe {
                let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
                let mut dev = None;
                let mut ctx = None;
                D3D11CreateDevice(
                    &adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                    Some(&levels),
                    D3D11_SDK_VERSION,
                    Some(&mut dev),
                    None,
                    Some(&mut ctx),
                )
                .expect("D3D11CreateDevice");
                let dev = dev.unwrap();
                let ctx = ctx.unwrap();
                if let Ok(mt) = dev.cast::<ID3D11Multithread>() {
                    let _ = mt.SetMultithreadProtected(true);
                }
                (dev, ctx)
            };
            {
                let _flush = D3D11FlushGuard(ctx.clone());
                let bgra = create_bgra_texture(&device, 640, 360).expect("bgra");
                let mut conv = BgraToNv12::new(&device, &ctx, 640, 360, 640, 360, 60).expect("BgraToNv12");
                let _ = conv.convert(&bgra).expect("warmup convert");
                let h0 = process_handle_count();
                for _ in 0..300 {
                    let _ = conv.convert(&bgra).expect("convert");
                }
                let h1 = process_handle_count();
                assert_eq!(
                    h1, h0,
                    "BgraToNv12::convert leaked handles over 300 frames ({h0} -> {h1})"
                );
                drop(conv);
                drop(bgra);
            }
            drop(ctx);
            drop(adapter);
            let rc = unsafe { com_refcount(&device) };
            assert_eq!(
                rc, 1,
                "ID3D11Device still has leaked COM references after BgraToNv12 drop (refcount={rc})"
            );
            drop(device);
        }

        // 2. Verify repeated HevcEncoder::create + drop releases COM refs and avoids the +750 handles/cycle leak.
        let run_encoder_cycle = || {
            let (adapter, _output, luid) = find_dxgi_output(&mon.device_name).expect("find_dxgi_output");
            let vendor_id = unsafe { adapter.GetDesc1().map(|d| d.VendorId).unwrap_or(0) };
            let (device, ctx) = unsafe {
                let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
                let mut dev = None;
                let mut ctx = None;
                D3D11CreateDevice(
                    &adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                    Some(&levels),
                    D3D11_SDK_VERSION,
                    Some(&mut dev),
                    None,
                    Some(&mut ctx),
                )
                .expect("D3D11CreateDevice");
                let dev = dev.unwrap();
                let ctx = ctx.unwrap();
                if let Ok(mt) = dev.cast::<ID3D11Multithread>() {
                    let _ = mt.SetMultithreadProtected(true);
                }
                (dev, ctx)
            };
            {
                let _flush = D3D11FlushGuard(ctx.clone());
                let bgra = create_bgra_texture(&device, 640, 360).expect("bgra");
                let mut conv = BgraToNv12::new(&device, &ctx, 640, 360, 640, 360, 60).expect("BgraToNv12");
                for _ in 0..10 {
                    let _ = conv.convert(&bgra).expect("convert");
                }
                let enc = HevcEncoder::create(&device, luid, vendor_id, 640, 360, 60, 8_000_000, false)
                    .expect("HevcEncoder::create");
                drop(enc);
                drop(conv);
                drop(bgra);
            }
            drop(ctx);
            drop(adapter);
            let rc = unsafe { com_refcount(&device) };
            assert_eq!(
                rc, 1,
                "ID3D11Device still has leaked COM references after HevcEncoder drop (refcount={rc})"
            );
            drop(device);
        };

        run_encoder_cycle();
        std::thread::sleep(Duration::from_millis(100));
        let baseline = process_handle_count();

        for _ in 0..5 {
            run_encoder_cycle();
        }
        std::thread::sleep(Duration::from_millis(100));
        let after = process_handle_count();
        let delta = after.saturating_sub(baseline);
        println!("encoder recreate handles: baseline={baseline} after_5x={after} delta=+{delta}");
        // Previously leaked ~3,750 handles over 5 cycles (+750/cycle); allow only minor GPU driver overhead.
        assert!(
            delta <= 64,
            "handle count grew by +{delta} over 5 encoder+converter cycles (baseline={baseline}, after={after})"
        );
    }
}
