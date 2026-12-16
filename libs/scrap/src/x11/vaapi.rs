use std::{
    collections::HashMap,
    ffi::{c_void, CString},
    io,
    os::raw::{c_char, c_int},
    slice,
    sync::{Arc, Mutex},
};

use base::message_proto::{EncodedVideoFrame, EncodedVideoFrames, VideoFrame};
use hbb_common::{
    anyhow::bail,
    bytes::Bytes,
    log, ResultType,
};

use crate::{
    codec::{enable_hwcodec_option, EncoderApi, EncoderCfg},
    hwcodec::{HwCodecConfig, HwRamEncoder},
    AdapterDevice, CodecFormat, EncodeInput, EncodeYuvFormat, Pixfmt,
};

use super::ffi::xcb_window_t;
use super::Rect;

#[repr(C)]
struct CVaapiX11Capturer {
    _private: [u8; 0],
}

#[repr(C)]
struct CVaapiVramEncoder {
    _private: [u8; 0],
}

type VaapiPacketCallback =
    extern "C" fn(data: *const u8, len: c_int, pts: i64, key: c_int, ctx: *mut c_void);

extern "C" {
    fn vaapi_x11_cap_create(
        x: i16,
        y: i16,
        w: u16,
        h: u16,
        root_hint: u32,
    ) -> *mut CVaapiX11Capturer;
    fn vaapi_x11_cap_hw_device(cap: *const CVaapiX11Capturer) -> *mut c_void;
    fn vaapi_x11_cap_frame(cap: *mut CVaapiX11Capturer, out_surface_id: *mut u32) -> c_int;
    fn vaapi_x11_cap_destroy(cap: *mut CVaapiX11Capturer);

    fn vaapi_vram_enc_create(
        hw_dev_ref_ptr: *mut c_void,
        codec_name: *const c_char,
        width: c_int,
        height: c_int,
        kbs: c_int,
        gop: c_int,
        fps: c_int,
        cb: VaapiPacketCallback,
        cb_ctx: *mut c_void,
    ) -> *mut CVaapiVramEncoder;
    fn vaapi_vram_enc_encode(
        enc: *mut CVaapiVramEncoder,
        rgb_surface_id: u32,
        pts_ms: i64,
    ) -> c_int;
    fn vaapi_vram_enc_encode_repeat(enc: *mut CVaapiVramEncoder, pts_ms: i64) -> c_int;
    fn vaapi_vram_enc_destroy(enc: *mut CVaapiVramEncoder);
}

const SURFACE_PTR_TAG: usize = 1usize << (usize::BITS - 1);

lazy_static::lazy_static! {
    static ref ENCODE_NOT_USE: Arc<Mutex<HashMap<String, bool>>> = Default::default();
}

pub fn set_not_use(video_service_name: String, not_use: bool) {
    if let Ok(mut guard) = ENCODE_NOT_USE.lock() {
        guard.insert(video_service_name, not_use);
    }
}

fn is_not_use() -> bool {
    ENCODE_NOT_USE
        .lock()
        .map(|g| g.values().any(|&v| v))
        .unwrap_or(false)
}

pub struct VaapiX11Capturer {
    raw: *mut CVaapiX11Capturer,
}

impl VaapiX11Capturer {
    pub fn new(root: xcb_window_t, rect: Rect) -> Option<Self> {
        let raw = unsafe { vaapi_x11_cap_create(rect.x, rect.y, rect.w, rect.h, root) };
        if raw.is_null() {
            log::info!(
                "X11 VA-API GPU capture unavailable for {}x{} at ({}, {}), falling back to XShm",
                rect.w,
                rect.h,
                rect.x,
                rect.y
            );
            None
        } else {
            log::info!(
                "X11 VA-API GPU capture initialized for {}x{} at ({}, {})",
                rect.w,
                rect.h,
                rect.x,
                rect.y
            );
            Some(Self { raw })
        }
    }

    pub fn hw_device(&self) -> *mut c_void {
        unsafe { vaapi_x11_cap_hw_device(self.raw) }
    }

    pub fn frame(&mut self) -> io::Result<*mut c_void> {
        let mut surface_id: u32 = 0;
        let rc = unsafe { vaapi_x11_cap_frame(self.raw, &mut surface_id) };
        match rc {
            0 => Ok(((surface_id as usize) | SURFACE_PTR_TAG) as *mut c_void),
            1 => Err(io::ErrorKind::WouldBlock.into()),
            _ => Err(io::Error::new(
                io::ErrorKind::Other,
                format!("vaapi_x11_cap_frame failed: {rc}"),
            )),
        }
    }
}

impl Drop for VaapiX11Capturer {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { vaapi_x11_cap_destroy(self.raw) };
            self.raw = std::ptr::null_mut();
        }
    }
}

#[derive(Debug, Clone)]
pub struct VaapiVramEncoderConfig {
    pub device: *mut c_void,
    pub codec_name: String,
    pub width: usize,
    pub height: usize,
    pub quality: f32,
    pub keyframe_interval: Option<usize>,
}

struct EncodedPacket {
    data: Vec<u8>,
    pts: i64,
    key: bool,
}

pub struct VaapiVramEncoder {
    raw: *mut CVaapiVramEncoder,
    packets: *mut Vec<EncodedPacket>,
    format: CodecFormat,
    width: usize,
    height: usize,
    bitrate: u32,
}

extern "C" fn on_packet(
    data: *const u8,
    len: c_int,
    pts: i64,
    key: c_int,
    ctx: *mut c_void,
) {
    if data.is_null() || len <= 0 || ctx.is_null() {
        return;
    }
    unsafe {
        let packets = &mut *(ctx as *mut Vec<EncodedPacket>);
        packets.push(EncodedPacket {
            data: slice::from_raw_parts(data, len as usize).to_vec(),
            pts,
            key: key != 0,
        });
    }
}

impl VaapiVramEncoder {
    pub fn try_get(device: &AdapterDevice, format: CodecFormat) -> Option<String> {
        if device.device.is_null() || !enable_hwcodec_option() || is_not_use() {
            return None;
        }
        let info = HwRamEncoder::try_get(format)?;
        if info.name == "h264_vaapi" || info.name == "hevc_vaapi" {
            Some(info.name)
        } else {
            None
        }
    }
}

impl EncoderApi for VaapiVramEncoder {
    fn new(cfg: EncoderCfg, _i444: bool) -> ResultType<Self>
    where
        Self: Sized,
    {
        let EncoderCfg::VaapiVRAM(config) = cfg else {
            bail!("encoder type mismatch");
        };
        if config.device.is_null() {
            bail!("VA-API device pointer is null");
        }
        let format = if config.codec_name.contains("h264") {
            CodecFormat::H264
        } else if config.codec_name.contains("hevc") {
            CodecFormat::H265
        } else {
            bail!("unsupported VA-API VRAM codec: {}", config.codec_name);
        };
        let bitrate = HwRamEncoder::bitrate(
            &config.codec_name,
            config.width,
            config.height,
            config.quality,
        );
        let gop = config.keyframe_interval.unwrap_or(i16::MAX as usize) as c_int;
        let cname = CString::new(config.codec_name.as_str())?;
        let packets = Box::into_raw(Box::new(Vec::<EncodedPacket>::new()));
        let raw = unsafe {
            vaapi_vram_enc_create(
                config.device,
                cname.as_ptr(),
                config.width as c_int,
                config.height as c_int,
                bitrate as c_int,
                gop,
                30,
                on_packet,
                packets as *mut c_void,
            )
        };
        if raw.is_null() {
            unsafe {
                let _ = Box::from_raw(packets);
            }
            bail!("failed to create VA-API VRAM encoder {}", config.codec_name);
        }
        log::info!(
            "Created Linux X11 VA-API GPU encoder {} ({}x{}, {} kbps)",
            config.codec_name,
            config.width,
            config.height,
            bitrate
        );
        Ok(Self {
            raw,
            packets,
            format,
            width: config.width,
            height: config.height,
            bitrate,
        })
    }

    fn encode_to_message(&mut self, frame: EncodeInput, ms: i64) -> ResultType<VideoFrame> {
        let packets = unsafe { &mut *self.packets };
        packets.clear();
        let repeated = matches!(frame, EncodeInput::Repeat);
        let rc = if repeated {
            unsafe { vaapi_vram_enc_encode_repeat(self.raw, ms) }
        } else {
            let (surf_ptr, rotation) = frame.texture()?;
            if rotation != 0 {
                bail!("rotation not supported");
            }
            if surf_ptr.is_null() {
                bail!("null VA-API surface");
            }
            let surface_id = (surf_ptr as usize & 0xFFFF_FFFF) as u32;
            unsafe { vaapi_vram_enc_encode(self.raw, surface_id, ms) }
        };
        if rc != 0 {
            bail!("VA-API VRAM encode failed: {rc}");
        }
        let mut frames = Vec::with_capacity(packets.len());
        for p in packets.drain(..) {
            frames.push(EncodedVideoFrame {
                data: Bytes::from(p.data),
                pts: p.pts,
                key: p.key,
                ..Default::default()
            });
        }
        let mut vf = VideoFrame::new();
        if repeated && frames.is_empty() {
            return Ok(vf);
        }
        if frames.is_empty() {
            bail!("no valid frame");
        }
        let frames = EncodedVideoFrames {
            frames: frames.into(),
            ..Default::default()
        };
        match self.format {
            CodecFormat::H264 => vf.set_h264s(frames),
            CodecFormat::H265 => vf.set_h265s(frames),
            _ => bail!("{:?} not supported", self.format),
        }
        Ok(vf)
    }

    fn yuvfmt(&self) -> EncodeYuvFormat {
        EncodeYuvFormat {
            pixfmt: Pixfmt::BGRA,
            w: self.width,
            h: self.height,
            stride: Vec::new(),
            u: 0,
            v: 0,
        }
    }

    fn input_texture(&self) -> bool {
        true
    }

    fn set_quality(&mut self, _ratio: f32) -> ResultType<()> {
        Ok(())
    }

    fn bitrate(&self) -> u32 {
        self.bitrate
    }

    fn support_changing_quality(&self) -> bool {
        false
    }

    fn latency_free(&self) -> bool {
        true
    }

    fn is_hardware(&self) -> bool {
        true
    }

    fn disable(&self) {
        HwCodecConfig::clear(false, true);
    }
}

impl Drop for VaapiVramEncoder {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { vaapi_vram_enc_destroy(self.raw) };
            self.raw = std::ptr::null_mut();
        }
        if !self.packets.is_null() {
            unsafe {
                let _ = Box::from_raw(self.packets);
            }
            self.packets = std::ptr::null_mut();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{common::x11::Display, TraitCapturer};

    #[test]
    fn try_get_rejects_null_device() {
        assert!(VaapiVramEncoder::try_get(&AdapterDevice::default(), CodecFormat::H264).is_none());
    }

    #[test]
    fn x11_vaapi_gpu_capture_and_encode_roundtrip() {
        if std::env::var_os("DISPLAY").is_none() || !crate::is_x11() {
            return;
        }
        let Ok(displays) = Display::all() else {
            return;
        };
        let Some(display) = displays.into_iter().next() else {
            return;
        };
        let mut capturer = match crate::common::x11::Capturer::new(display) {
            Ok(c) => c,
            Err(_) => return,
        };
        let dev = capturer.device();
        if dev.device.is_null() {
            return;
        }
        let w = capturer.width();
        let h = capturer.height();
        let mut encoder = VaapiVramEncoder::new(
            EncoderCfg::VaapiVRAM(VaapiVramEncoderConfig {
                device: dev.device,
                codec_name: "h264_vaapi".to_owned(),
                width: w,
                height: h,
                quality: 1.5,
                keyframe_interval: Some(60),
            }),
            false,
        )
        .expect("h264_vaapi GPU encoder should open when VA-API device is available");

        assert!(encoder.input_texture());
        assert!(!encoder.support_changing_quality());
        assert!(encoder.latency_free());
        assert!(encoder.is_hardware());

        capturer.set_output_texture(true);
        let frame = capturer
            .frame(std::time::Duration::from_millis(33))
            .expect("first X11 GPU texture frame should succeed");
        let mut yuv = Vec::new();
        let mut mid = Vec::new();
        let EncodeInput::Texture((ptr, rot)) = frame
            .to(encoder.yuvfmt(), &mut yuv, &mut mid)
            .expect("Frame::Texture conversion should stay Texture")
        else {
            panic!("expected EncodeInput::Texture, not CPU YUV");
        };
        assert_eq!(rot, 0);
        assert!(!ptr.is_null());

        let vf = encoder
            .encode_to_message(EncodeInput::Texture((ptr, rot)), 0)
            .expect("h264_vaapi GPU encode should succeed");
        let Some(base::message_proto::video_frame::Union::H264s(h264s)) = vf.union else {
            panic!("expected H264s video frame");
        };
        assert!(!h264s.frames.is_empty());
        assert!(!h264s.frames[0].data.is_empty());
        assert!(h264s.frames[0].key);

        let repeat_vf = encoder
            .encode_to_message(EncodeInput::Repeat, 33)
            .expect("h264_vaapi GPU repeat encode should succeed");
        let Some(base::message_proto::video_frame::Union::H264s(rep_h264s)) = repeat_vf.union
        else {
            panic!("expected H264s repeat video frame");
        };
        assert!(!rep_h264s.frames.is_empty());
        assert!(!rep_h264s.frames[0].data.is_empty());
    }
}
