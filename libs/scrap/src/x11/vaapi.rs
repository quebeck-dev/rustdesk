use std::{
    collections::HashMap,
    ffi::{c_void, CString},
    io,
    os::raw::{c_char, c_int},
    slice,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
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
    fn vaapi_vram_enc_set_bitrate(enc: *mut CVaapiVramEncoder, kbs: c_int) -> c_int;
    fn vaapi_vram_enc_is_inplace_rc(enc: *const CVaapiVramEncoder) -> c_int;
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
    codec_name: String,
    width: usize,
    height: usize,
    bitrate: u32,
    last_reconfig: Option<Instant>,
}

const VAAPI_UPGRADE_COOLDOWN: Duration = Duration::from_secs(15);

fn next_vaapi_bitrate(
    current_kbs: u32,
    requested_kbs: u32,
    elapsed_since_last: Option<Duration>,
    inplace_rc: bool,
) -> Option<u32> {
    if requested_kbs == 0 || requested_kbs == current_kbs {
        return None;
    }
    if current_kbs == 0 {
        return Some(requested_kbs);
    }
    if inplace_rc {
        // In-place VAEncMiscParameterTypeRateControl updates bitrate without an IDR reset.
        if current_kbs.abs_diff(requested_kbs).saturating_mul(20) >= current_kbs {
            return Some(requested_kbs);
        }
        return None;
    }
    if requested_kbs < current_kbs {
        // Apply >=20% congestion cuts immediately so Send-Q drains without delay.
        if requested_kbs.saturating_mul(5) <= current_kbs.saturating_mul(4) {
            return Some(requested_kbs);
        }
        return None;
    }
    // Gate upward climbs with a 15s cooldown and >=25% threshold to avoid IDR oscillation.
    if elapsed_since_last.is_some_and(|d| d < VAAPI_UPGRADE_COOLDOWN) {
        return None;
    }
    if requested_kbs < current_kbs.saturating_add(current_kbs / 4) {
        return None;
    }
    // Clamp gradual ABR probes to +33% per step; allow full jumps on >=2x preset switches.
    let target = if requested_kbs >= current_kbs.saturating_mul(2) {
        requested_kbs
    } else {
        requested_kbs.min(current_kbs.saturating_add((current_kbs / 3).max(1)))
    };
    Some(target)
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
            codec_name: config.codec_name,
            width: config.width,
            height: config.height,
            bitrate,
            last_reconfig: None,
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

    fn set_quality(&mut self, ratio: f32) -> ResultType<()> {
        let requested_bitrate = HwRamEncoder::bitrate(&self.codec_name, self.width, self.height, ratio);
        let inplace_rc = unsafe { vaapi_vram_enc_is_inplace_rc(self.raw) != 0 };
        let elapsed = self.last_reconfig.map(|t| t.elapsed());
        if let Some(new_bitrate) =
            next_vaapi_bitrate(self.bitrate, requested_bitrate, elapsed, inplace_rc)
        {
            let rc = unsafe { vaapi_vram_enc_set_bitrate(self.raw, new_bitrate as c_int) };
            if rc != 0 {
                bail!("VA-API VRAM set bitrate failed: {rc}");
            }
            log::info!(
                "Updated Linux X11 VA-API GPU encoder {} bitrate ({}): {} -> {} kbps (ratio={ratio:.3})",
                self.codec_name,
                if inplace_rc { "in-place" } else { "reopen" },
                self.bitrate,
                new_bitrate
            );
            self.bitrate = new_bitrate;
            self.last_reconfig = Some(Instant::now());
        }
        Ok(())
    }

    fn bitrate(&self) -> u32 {
        self.bitrate
    }

    fn support_changing_quality(&self) -> bool {
        true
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
    use crate::{Capturer, Display, TraitCapturer};

    #[test]
    fn try_get_rejects_null_device() {
        assert!(VaapiVramEncoder::try_get(&AdapterDevice::default(), CodecFormat::H264).is_none());
    }

    #[test]
    fn dynamic_bitrate_reconfigure_threshold_skips_noise_and_applies_meaningful_steps() {
        assert_eq!(next_vaapi_bitrate(5000, 0, None, false), None);
        assert_eq!(next_vaapi_bitrate(5000, 5000, None, false), None);
        assert_eq!(next_vaapi_bitrate(5000, 4200, None, false), None);
        assert_eq!(next_vaapi_bitrate(5000, 6000, None, false), None);

        // In-place VA-API RC tracks >=5% steps smoothly in both directions without cooldown.
        assert_eq!(
            next_vaapi_bitrate(5000, 5100, Some(Duration::from_secs(1)), true),
            None
        );
        assert_eq!(
            next_vaapi_bitrate(5000, 5250, Some(Duration::from_secs(1)), true),
            Some(5250)
        );
        assert_eq!(
            next_vaapi_bitrate(5000, 4750, Some(Duration::from_secs(1)), true),
            Some(4750)
        );

        // Fallback reopen path: downward >=20% cuts apply immediately.
        assert_eq!(
            next_vaapi_bitrate(5000, 4000, Some(Duration::from_secs(1)), false),
            Some(4000)
        );
        assert_eq!(
            next_vaapi_bitrate(5000, 2000, Some(Duration::from_secs(0)), false),
            Some(2000)
        );

        // Fallback reopen path: upward climbs are cooldown-gated and clamped to +33% below 2x.
        assert_eq!(
            next_vaapi_bitrate(1200, 1900, Some(Duration::from_secs(5)), false),
            None
        );
        assert_eq!(
            next_vaapi_bitrate(1200, 1900, Some(Duration::from_secs(15)), false),
            Some(1600)
        );
        assert_eq!(
            next_vaapi_bitrate(1200, 3000, Some(Duration::from_secs(15)), false),
            Some(3000)
        );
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
        let mut capturer = match Capturer::new(display) {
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
        assert!(encoder.support_changing_quality());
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

        let high_bitrate = encoder.bitrate();
        encoder
            .set_quality(0.3)
            .expect("dynamic bitrate reduction on h264_vaapi should succeed");
        assert!(encoder.bitrate() < high_bitrate);

        let reduced_repeat = encoder
            .encode_to_message(EncodeInput::Repeat, 66)
            .expect("repeat encode after dynamic bitrate change should succeed");
        let Some(base::message_proto::video_frame::Union::H264s(reduced_h264s)) =
            reduced_repeat.union
        else {
            panic!("expected H264s repeat frame after bitrate change");
        };
        assert!(!reduced_h264s.frames.is_empty());
        assert!(!reduced_h264s.frames[0].data.is_empty());
        assert!(!reduced_h264s.frames[0].key);
    }
}
