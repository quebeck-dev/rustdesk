use std::{
    io, mem, ptr, slice,
    time::{Duration, Instant},
};
pub mod gdi;
pub use gdi::CapturerGDI;
pub mod hdr;
pub mod mag;

use winapi::{
    shared::{
        dxgi::*,
        dxgi1_2::*,
        dxgi1_6::*,
        dxgiformat::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT},
        dxgitype::*,
        minwindef::{DWORD, FALSE, TRUE, UINT},
        ntdef::LONG,
        windef::{HMONITOR, RECT},
        winerror::*,
    },
    um::{
        d3d11::*, d3dcommon::D3D_DRIVER_TYPE_UNKNOWN, unknwnbase::IUnknown, wingdi::*,
        winnt::HRESULT, winuser::*,
    },
};

use crate::RotationMode::*;

use crate::{AdapterDevice, Frame, PixelBuffer};
use std::ffi::c_void;

pub struct ComPtr<T>(*mut T);
impl<T> ComPtr<T> {
    fn is_null(&self) -> bool {
        self.0.is_null()
    }
}
impl<T> Drop for ComPtr<T> {
    fn drop(&mut self) {
        unsafe {
            if !self.is_null() {
                (*(self.0 as *mut IUnknown)).Release();
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum FrameState {
    Idle,
    Acquired,
    Mapped,
}

const DUPLICATE_OUTPUT_RETRY_WINDOW: Duration = Duration::from_secs(5);
const DUPLICATE_OUTPUT_BACKOFF_MS: &[u64] = &[50, 50, 100, 100, 150, 200, 250, 300, 400, 500];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DisplayGeometry {
    origin: (LONG, LONG),
    width: LONG,
    height: LONG,
}

fn is_retryable_duplicate_error(hres: HRESULT) -> bool {
    matches!(
        hres,
        E_ACCESSDENIED
            | DXGI_ERROR_NOT_CURRENTLY_AVAILABLE
            | DXGI_ERROR_ACCESS_LOST
            | DXGI_ERROR_MODE_CHANGE_IN_PROGRESS
    )
}

fn duplicate_output_retry_delay(attempt: usize) -> Duration {
    let idx = attempt.min(DUPLICATE_OUTPUT_BACKOFF_MS.len() - 1);
    Duration::from_millis(DUPLICATE_OUTPUT_BACKOFF_MS[idx])
}

fn should_continue_duplicate_retry(hres: HRESULT, elapsed: Duration) -> bool {
    is_retryable_duplicate_error(hres) && elapsed < DUPLICATE_OUTPUT_RETRY_WINDOW
}

fn adopt_display_geometry(current: &mut DisplayGeometry, refreshed: DisplayGeometry) -> bool {
    if *current != refreshed {
        *current = refreshed;
        true
    } else {
        false
    }
}

pub struct Capturer {
    device: ComPtr<ID3D11Device>,
    display: Display,
    context: ComPtr<ID3D11DeviceContext>,
    duplication: ComPtr<IDXGIOutputDuplication>,
    fastlane: bool,
    surface: ComPtr<IDXGISurface>,
    texture: ComPtr<ID3D11Texture2D>,
    width: usize,
    height: usize,
    rotated: Vec<u8>,
    gdi_capturer: Option<CapturerGDI>,
    gdi_buffer: Vec<u8>,
    saved_raw_data: Vec<u8>, // for faster compare and copy
    output_texture: bool,
    adapter_desc1: DXGI_ADAPTER_DESC1,
    rotate: Rotate,
    frame_state: FrameState,
    hdr: Option<hdr::HdrToSdr>,
    last_recover_hres: Option<HRESULT>,
}

impl Capturer {
    pub fn new(mut display: Display) -> io::Result<Capturer> {
        let mut device = ComPtr(ptr::null_mut());
        let mut context = ComPtr(ptr::null_mut());
        let mut duplication = ptr::null_mut();
        #[allow(invalid_value)]
        let mut desc = unsafe { mem::MaybeUninit::uninit().assume_init() };
        #[allow(invalid_value)]
        let mut adapter_desc1 = unsafe { mem::MaybeUninit::uninit().assume_init() };
        let mut gdi_capturer = None;

        let mut res = if display.gdi {
            wrap_hresult(1)
        } else {
            let mut geometry = DisplayGeometry {
                origin: display.origin(),
                width: display.width(),
                height: display.height(),
            };
            let device_name = display.name().to_vec();
            let retry_started = Instant::now();
            let mut last_hres = S_OK;
            let mut last_logged_hres: Option<(HRESULT, bool)> = None;
            let mut attempts_tried = 0usize;
            let mut recreated = false;

            loop {
                let attempt = attempts_tried;
                if attempt > 0 {
                    // Release all prior DXGI/D3D11 COM objects before building a fresh factory,
                    // keeping `display.desc` intact in case retries exhaust into temporary GDI.
                    context = ComPtr(ptr::null_mut());
                    device = ComPtr(ptr::null_mut());
                    display.inner = ComPtr(ptr::null_mut());
                    display.adapter = ComPtr(ptr::null_mut());
                    recreated = true;

                    let Some(refreshed) = Self::refresh_display(&device_name) else {
                        if retry_started.elapsed() >= DUPLICATE_OUTPUT_RETRY_WINDOW {
                            break;
                        }
                        std::thread::sleep(duplicate_output_retry_delay(attempt - 1));
                        attempts_tried += 1;
                        continue;
                    };
                    let refreshed_geom = DisplayGeometry {
                        origin: refreshed.origin(),
                        width: refreshed.width(),
                        height: refreshed.height(),
                    };
                    if adopt_display_geometry(&mut geometry, refreshed_geom) {
                        hbb_common::log::info!(
                            "DXGI adopted updated display geometry during retry {}: {:?} {}x{}",
                            attempt,
                            geometry.origin,
                            geometry.width,
                            geometry.height
                        );
                    }
                    display = refreshed;
                }

                attempts_tried += 1;
                if device.is_null() {
                    match unsafe { Self::create_d3d11_device(display.adapter.0) } {
                        Ok((new_device, new_context, new_desc)) => {
                            device = new_device;
                            context = new_context;
                            adapter_desc1 = new_desc;
                        }
                        Err(hres) => {
                            last_hres = hres;
                            if last_logged_hres != Some((hres, recreated)) {
                                hbb_common::log::warn!(
                                    "DXGI D3D11CreateDevice attempt {} failed: hr={:#x} (recreated={})",
                                    attempts_tried,
                                    hres as u32,
                                    recreated
                                );
                                last_logged_hres = Some((hres, recreated));
                            }
                            if (attempt == 0 && !is_retryable_duplicate_error(hres))
                                || retry_started.elapsed() >= DUPLICATE_OUTPUT_RETRY_WINDOW
                            {
                                break;
                            }
                            std::thread::sleep(duplicate_output_retry_delay(attempt));
                            continue;
                        }
                    }
                }

                let is_last = retry_started.elapsed() >= DUPLICATE_OUTPUT_RETRY_WINDOW;
                duplication = ptr::null_mut();
                let hres =
                    unsafe { Self::duplicate_output(&display, device.0, &mut duplication, is_last) };
                if hres == S_OK {
                    if attempt > 0 {
                        hbb_common::log::info!(
                            "DXGI DuplicateOutput succeeded on attempt {} after {} ms (recreated={}, geometry={:?} {}x{})",
                            attempts_tried,
                            retry_started.elapsed().as_millis(),
                            recreated,
                            geometry.origin,
                            geometry.width,
                            geometry.height
                        );
                    }
                    last_hres = S_OK;
                    break;
                }
                if !duplication.is_null() {
                    drop(ComPtr(duplication));
                    duplication = ptr::null_mut();
                }
                last_hres = hres;
                let retryable = is_retryable_duplicate_error(hres);
                if last_logged_hres != Some((hres, recreated)) {
                    hbb_common::log::warn!(
                        "DXGI DuplicateOutput attempt {} failed: hr={:#x} (recreated={}, retryable={}, geometry={:?} {}x{})",
                        attempts_tried,
                        hres as u32,
                        recreated,
                        retryable,
                        geometry.origin,
                        geometry.width,
                        geometry.height
                    );
                    last_logged_hres = Some((hres, recreated));
                }
                if !should_continue_duplicate_retry(hres, retry_started.elapsed()) {
                    break;
                }
                std::thread::sleep(duplicate_output_retry_delay(attempt));
            }

            if last_hres != S_OK {
                hbb_common::log::warn!(
                    "DXGI DuplicateOutput failed after {} attempt(s) in {} ms: hr={:#x}, falling back to temporary GDI",
                    attempts_tried,
                    retry_started.elapsed().as_millis(),
                    last_hres as u32
                );
                context = ComPtr(ptr::null_mut());
                device = ComPtr(ptr::null_mut());
                display.inner = ComPtr(ptr::null_mut());
                display.adapter = ComPtr(ptr::null_mut());
                wrap_hresult(last_hres)
            } else {
                Ok(())
            }
        };

        if res.is_err() {
            gdi_capturer = display.create_gdi();
            println!("Fallback to GDI");
            if gdi_capturer.is_some() {
                res = Ok(());
            }
        }

        res?;

        if !duplication.is_null() {
            unsafe {
                (*duplication).GetDesc(&mut desc);
            }
        }
        let rotate = Self::create_rotations(device.0, context.0, &display);

        Ok(Capturer {
            device,
            context,
            duplication: ComPtr(duplication),
            fastlane: desc.DesktopImageInSystemMemory == TRUE
                && desc.ModeDesc.Format != DXGI_FORMAT_R16G16B16A16_FLOAT,
            surface: ComPtr(ptr::null_mut()),
            texture: ComPtr(ptr::null_mut()),
            width: display.width() as usize,
            height: display.height() as usize,
            display,
            rotated: Vec::new(),
            gdi_capturer,
            gdi_buffer: Vec::new(),
            saved_raw_data: Vec::new(),
            output_texture: false,
            adapter_desc1,
            rotate,
            frame_state: FrameState::Idle,
            hdr: None,
            last_recover_hres: None,
        })
    }

    unsafe fn create_d3d11_device(
        adapter: *mut IDXGIAdapter1,
    ) -> Result<
        (
            ComPtr<ID3D11Device>,
            ComPtr<ID3D11DeviceContext>,
            DXGI_ADAPTER_DESC1,
        ),
        HRESULT,
    > {
        let mut device = ptr::null_mut();
        let mut context = ptr::null_mut();
        #[allow(invalid_value)]
        let mut adapter_desc1 = mem::MaybeUninit::uninit().assume_init();
        let hres = D3D11CreateDevice(
            adapter as *mut _,
            D3D_DRIVER_TYPE_UNKNOWN,
            ptr::null_mut(), // No software rasterizer.
            0,               // No device flags.
            ptr::null_mut(), // Feature levels.
            0,               // Feature levels' length.
            D3D11_SDK_VERSION,
            &mut device,
            ptr::null_mut(),
            &mut context,
        );
        if hres != S_OK {
            return Err(hres);
        }
        let device = ComPtr(device);
        let context = ComPtr(context);
        let desc_hres = (*adapter).GetDesc1(&mut adapter_desc1);
        if desc_hres != S_OK {
            return Err(desc_hres);
        }
        Ok((device, context, adapter_desc1))
    }

    fn refresh_display(device_name: &[u16]) -> Option<Display> {
        let displays = Displays::new().ok()?;
        displays
            .into_iter()
            .find(|d| d.is_online() && d.width() > 0 && d.height() > 0 && d.name() == device_name)
    }

    pub fn origin(&self) -> (LONG, LONG) {
        self.display.origin()
    }

    pub fn width(&self) -> usize {
        self.width
    }

    pub fn height(&self) -> usize {
        self.height
    }

    fn empty_rotations() -> Rotate {
        Rotate {
            video_context: ComPtr(ptr::null_mut()),
            video_device: ComPtr(ptr::null_mut()),
            video_processor_enum: ComPtr(ptr::null_mut()),
            video_processor: ComPtr(ptr::null_mut()),
            texture: (ComPtr(ptr::null_mut()), false),
        }
    }

    pub fn try_recover_dxgi(&mut self) -> io::Result<bool> {
        if !self.is_gdi() {
            return Ok(false);
        }
        let device_name = self.display.name().to_vec();
        if device_name.is_empty() {
            return Ok(false);
        }
        let _ = self.release_frame();
        self.hdr = None;
        self.surface = ComPtr(ptr::null_mut());
        self.texture = ComPtr(ptr::null_mut());
        self.duplication = ComPtr(ptr::null_mut());
        self.rotate = Self::empty_rotations();
        self.context = ComPtr(ptr::null_mut());
        self.device = ComPtr(ptr::null_mut());
        self.display.inner = ComPtr(ptr::null_mut());
        self.display.adapter = ComPtr(ptr::null_mut());

        let Some(refreshed) = Self::refresh_display(&device_name) else {
            return Ok(false);
        };
        let (new_device, new_context, new_desc) =
            match unsafe { Self::create_d3d11_device(refreshed.adapter.0) } {
                Ok(created) => created,
                Err(hres) => {
                    if self.last_recover_hres != Some(hres) {
                        hbb_common::log::warn!(
                            "DXGI recovery D3D11CreateDevice failed: hr={:#x} (recreated=true)",
                            hres as u32
                        );
                        self.last_recover_hres = Some(hres);
                    }
                    return Ok(false);
                }
            };
        let mut duplication = ptr::null_mut();
        let hres =
            unsafe { Self::duplicate_output(&refreshed, new_device.0, &mut duplication, false) };
        if hres != S_OK {
            if !duplication.is_null() {
                drop(ComPtr(duplication));
            }
            if self.last_recover_hres != Some(hres) {
                hbb_common::log::warn!(
                    "DXGI recovery DuplicateOutput failed: hr={:#x} (recreated=true, geometry={:?} {}x{})",
                    hres as u32,
                    refreshed.origin(),
                    refreshed.width(),
                    refreshed.height()
                );
                self.last_recover_hres = Some(hres);
            }
            return Ok(false);
        }

        let mut desc: DXGI_OUTDUPL_DESC = unsafe { mem::zeroed() };
        unsafe {
            (*duplication).GetDesc(&mut desc);
        }
        let rotate = Self::create_rotations(new_device.0, new_context.0, &refreshed);
        self.width = refreshed.width() as usize;
        self.height = refreshed.height() as usize;
        self.display = refreshed;
        self.device = new_device;
        self.context = new_context;
        self.adapter_desc1 = new_desc;
        self.duplication = ComPtr(duplication);
        self.fastlane = desc.DesktopImageInSystemMemory == TRUE
            && desc.ModeDesc.Format != DXGI_FORMAT_R16G16B16A16_FLOAT;
        self.rotate = rotate;
        self.frame_state = FrameState::Idle;
        self.last_recover_hres = None;
        self.cancel_gdi();
        hbb_common::log::info!(
            "DXGI recovery DuplicateOutput succeeded (recreated=true, geometry={:?} {}x{})",
            self.display.origin(),
            self.width,
            self.height
        );
        Ok(true)
    }

    // Asks for the float desktop that HDR mode composes so it can be tone-mapped;
    // the legacy call would hand back DXGI's clipped BGRA8 conversion instead.
    // Only where IDXGIOutput6 (Windows 10 1703) exists, since that is what later
    // tells an HDR desktop from a WCG one; Microsoft's duplication sample gates
    // the float request the same way.
    unsafe fn duplicate_output(
        display: &Display,
        device: *mut ID3D11Device,
        duplication: &mut *mut IDXGIOutputDuplication,
        log_retryable_warn: bool,
    ) -> HRESULT {
        if !hdr::UNAVAILABLE.load(std::sync::atomic::Ordering::Relaxed) {
            let mut output6: *mut IDXGIOutput6 = ptr::null_mut();
            (*display.inner.0).QueryInterface(
                &IID_IDXGIOutput6,
                &mut output6 as *mut *mut _ as *mut *mut _,
            );
            if !output6.is_null() {
                let output6 = ComPtr(output6);
                let formats = [DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_B8G8R8A8_UNORM];
                let hres = (*output6.0).DuplicateOutput1(
                    device as *mut _,
                    0,
                    formats.len() as UINT,
                    formats.as_ptr(),
                    duplication,
                );
                if hres == S_OK {
                    return hres;
                }
                if log_retryable_warn || !is_retryable_duplicate_error(hres) {
                    hbb_common::log::warn!(
                        "HDR DuplicateOutput1 failed: hr={:#x}, fallback=DuplicateOutput",
                        hres as u32
                    );
                }
            }
        }
        (*display.inner.0).DuplicateOutput(device as *mut _, duplication)
    }

    unsafe fn tonemap(
        &mut self,
        source: *mut ID3D11Texture2D,
        desc: &D3D11_TEXTURE2D_DESC,
    ) -> io::Result<*mut ID3D11Texture2D> {
        if self.hdr.is_none() {
            match hdr::HdrToSdr::new(
                self.device.0,
                self.context.0,
                self.display.inner.0,
                &self.display.desc.DeviceName,
            ) {
                Ok(hdr) => self.hdr = Some(hdr),
                Err(err) => return self.abandon_tonemap(err),
            }
        }
        let converted = match self.hdr.as_mut() {
            Some(hdr) => hdr.convert(source, desc),
            None => Err(io::Error::new(io::ErrorKind::Other, "no tone-map")),
        };
        match converted {
            Ok(texture) => Ok(texture),
            Err(err) => self.abandon_tonemap(err),
        }
    }

    // Drops the tone-map and re-duplicates the output the legacy way, so DXGI
    // hands over clipped BGRA8 (the pre-HDR behaviour). If re-duplication fails,
    // switch to GDI before returning. The caller sees WouldBlock and asks again.
    unsafe fn abandon_tonemap<T>(&mut self, err: io::Error) -> io::Result<T> {
        if hdr::is_permanent(&err) {
            hdr::UNAVAILABLE.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        hbb_common::log::error!("HDR tone-map failed, re-duplicating without it: {err}");
        self.hdr = None;
        if let Err(release_err) = self.release_frame() {
            hbb_common::log::warn!("DXGI frame cleanup failed while disabling HDR: {release_err}");
        }
        self.duplication = ComPtr(ptr::null_mut());
        let mut duplication = ptr::null_mut();
        let result = wrap_hresult(
            (*self.display.inner.0).DuplicateOutput(self.device.0 as *mut _, &mut duplication),
        );
        if let Err(err) = result {
            if self.set_gdi() {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            return Err(err);
        }
        self.duplication = ComPtr(duplication);
        let mut desc: DXGI_OUTDUPL_DESC = mem::zeroed();
        (*duplication).GetDesc(&mut desc);
        self.fastlane = desc.DesktopImageInSystemMemory == TRUE;
        Err(io::ErrorKind::WouldBlock.into())
    }

    fn create_rotations(
        device: *mut ID3D11Device,
        context: *mut ID3D11DeviceContext,
        display: &Display,
    ) -> Rotate {
        let mut video_context: *mut ID3D11VideoContext = ptr::null_mut();
        let mut video_device: *mut ID3D11VideoDevice = ptr::null_mut();
        let mut video_processor_enum: *mut ID3D11VideoProcessorEnumerator = ptr::null_mut();
        let mut video_processor: *mut ID3D11VideoProcessor = ptr::null_mut();
        let processor_rotation = match display.rotation() {
            DXGI_MODE_ROTATION_ROTATE90 => Some(D3D11_VIDEO_PROCESSOR_ROTATION_90),
            DXGI_MODE_ROTATION_ROTATE180 => Some(D3D11_VIDEO_PROCESSOR_ROTATION_180),
            DXGI_MODE_ROTATION_ROTATE270 => Some(D3D11_VIDEO_PROCESSOR_ROTATION_270),
            _ => None,
        };
        if let Some(processor_rotation) = processor_rotation {
            println!("create rotations");
            if !device.is_null() && !context.is_null() {
                unsafe {
                    (*context).QueryInterface(
                        &IID_ID3D11VideoContext,
                        &mut video_context as *mut *mut _ as *mut *mut _,
                    );
                    if !video_context.is_null() {
                        (*device).QueryInterface(
                            &IID_ID3D11VideoDevice,
                            &mut video_device as *mut *mut _ as *mut *mut _,
                        );
                        if !video_device.is_null() {
                            let (input_width, input_height) = match display.rotation() {
                                DXGI_MODE_ROTATION_ROTATE90 | DXGI_MODE_ROTATION_ROTATE270 => {
                                    (display.height(), display.width())
                                }
                                _ => (display.width(), display.height()),
                            };
                            let (output_width, output_height) = (display.width(), display.height());
                            let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                                InputFrameRate: DXGI_RATIONAL {
                                    Numerator: 30,
                                    Denominator: 1,
                                },
                                InputWidth: input_width as _,
                                InputHeight: input_height as _,
                                OutputFrameRate: DXGI_RATIONAL {
                                    Numerator: 30,
                                    Denominator: 1,
                                },
                                OutputWidth: output_width as _,
                                OutputHeight: output_height as _,
                                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                            };
                            (*video_device).CreateVideoProcessorEnumerator(
                                &content_desc,
                                &mut video_processor_enum,
                            );
                            if !video_processor_enum.is_null() {
                                let mut caps: D3D11_VIDEO_PROCESSOR_CAPS = mem::zeroed();
                                if S_OK == (*video_processor_enum).GetVideoProcessorCaps(&mut caps)
                                {
                                    if caps.FeatureCaps
                                        & D3D11_VIDEO_PROCESSOR_FEATURE_CAPS_ROTATION
                                        != 0
                                    {
                                        (*video_device).CreateVideoProcessor(
                                            video_processor_enum,
                                            0,
                                            &mut video_processor,
                                        );
                                        if !video_processor.is_null() {
                                            (*video_context).VideoProcessorSetStreamRotation(
                                                video_processor,
                                                0,
                                                TRUE,
                                                processor_rotation,
                                            );
                                            (*video_context)
                                                .VideoProcessorSetStreamAutoProcessingMode(
                                                    video_processor,
                                                    0,
                                                    FALSE,
                                                );
                                            (*video_context).VideoProcessorSetStreamFrameFormat(
                                                video_processor,
                                                0,
                                                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                                            );
                                            (*video_context).VideoProcessorSetStreamSourceRect(
                                                video_processor,
                                                0,
                                                TRUE,
                                                &RECT {
                                                    left: 0,
                                                    top: 0,
                                                    right: input_width as _,
                                                    bottom: input_height as _,
                                                },
                                            );
                                            (*video_context).VideoProcessorSetStreamDestRect(
                                                video_processor,
                                                0,
                                                TRUE,
                                                &RECT {
                                                    left: 0,
                                                    top: 0,
                                                    right: output_width as _,
                                                    bottom: output_height as _,
                                                },
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        let video_context = ComPtr(video_context);
        let video_device = ComPtr(video_device);
        let video_processor_enum = ComPtr(video_processor_enum);
        let video_processor = ComPtr(video_processor);
        let rotated_texture = ComPtr(ptr::null_mut());
        Rotate {
            video_context,
            video_device,
            video_processor_enum,
            video_processor,
            texture: (rotated_texture, false),
        }
    }

    pub fn is_gdi(&self) -> bool {
        self.gdi_capturer.is_some()
    }

    pub fn set_gdi(&mut self) -> bool {
        self.gdi_capturer = self.display.create_gdi();
        if self.is_gdi() {
            let _ = self.release_frame();
            self.hdr = None;
            self.surface = ComPtr(ptr::null_mut());
            self.texture = ComPtr(ptr::null_mut());
            self.duplication = ComPtr(ptr::null_mut());
        }
        self.is_gdi()
    }

    pub fn cancel_gdi(&mut self) {
        self.gdi_buffer = Vec::new();
        self.gdi_capturer.take();
    }

    #[cfg(feature = "vram")]
    pub fn set_output_texture(&mut self, texture: bool) {
        self.output_texture = texture;
    }

    /// Probe duplication access without copying or mapping desktop pixels.
    pub fn probe_frame(&mut self) -> io::Result<()> {
        const NO_WAIT: UINT = 0;
        if self.is_gdi() || self.duplication.is_null() {
            return Err(io::ErrorKind::AddrNotAvailable.into());
        }
        // Release just before acquiring again to avoid redundant DXGI copies between polls.
        self.release_frame()?;
        let mut info = mem::MaybeUninit::<DXGI_OUTDUPL_FRAME_INFO>::uninit();
        let mut frame = ptr::null_mut();
        wrap_hresult(unsafe {
            (*self.duplication.0).AcquireNextFrame(NO_WAIT, info.as_mut_ptr(), &mut frame)
        })?;
        self.frame_state = FrameState::Acquired;
        drop(ComPtr(frame));
        Ok(())
    }

    unsafe fn load_frame(&mut self, timeout: UINT) -> io::Result<(*const u8, i32)> {
        if self.duplication.0.is_null() {
            return Err(io::ErrorKind::AddrNotAvailable.into());
        }
        let mut frame = ptr::null_mut();
        #[allow(invalid_value)]
        let mut info = mem::MaybeUninit::uninit().assume_init();

        wrap_hresult((*self.duplication.0).AcquireNextFrame(timeout, &mut info, &mut frame))?;
        self.frame_state = FrameState::Acquired;
        let frame = ComPtr(frame);

        if *info.LastPresentTime.QuadPart() == 0 {
            return Err(std::io::ErrorKind::WouldBlock.into());
        }

        #[allow(invalid_value)]
        let mut rect = mem::MaybeUninit::uninit().assume_init();
        if self.fastlane {
            wrap_hresult((*self.duplication.0).MapDesktopSurface(&mut rect))?;
            self.frame_state = FrameState::Mapped;
        } else {
            self.surface = ComPtr(self.ohgodwhat(frame.0)?);
            wrap_hresult((*self.surface.0).Map(&mut rect, DXGI_MAP_READ))?;
            self.frame_state = FrameState::Mapped;
        }
        Ok((rect.pBits, rect.Pitch))
    }

    // copy from GPU memory to system memory
    unsafe fn ohgodwhat(&mut self, frame: *mut IDXGIResource) -> io::Result<*mut IDXGISurface> {
        let mut texture: *mut ID3D11Texture2D = ptr::null_mut();
        (*frame).QueryInterface(
            &IID_ID3D11Texture2D,
            &mut texture as *mut *mut _ as *mut *mut _,
        );
        let texture = ComPtr(texture);

        #[allow(invalid_value)]
        let mut texture_desc = mem::MaybeUninit::uninit().assume_init();
        (*texture.0).GetDesc(&mut texture_desc);

        let mut source = texture.0;
        if texture_desc.Format == DXGI_FORMAT_R16G16B16A16_FLOAT {
            source = self.tonemap(texture.0, &texture_desc)?;
            (*source).GetDesc(&mut texture_desc);
        }

        texture_desc.Usage = D3D11_USAGE_STAGING;
        texture_desc.BindFlags = 0;
        texture_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
        texture_desc.MiscFlags = 0;

        let mut readable = ptr::null_mut();
        wrap_hresult((*self.device.0).CreateTexture2D(
            &mut texture_desc,
            ptr::null(),
            &mut readable,
        ))?;
        (*readable).SetEvictionPriority(DXGI_RESOURCE_PRIORITY_MAXIMUM);
        let readable = ComPtr(readable);

        let mut surface = ptr::null_mut();
        (*readable.0).QueryInterface(
            &IID_IDXGISurface,
            &mut surface as *mut *mut _ as *mut *mut _,
        );

        (*self.context.0).CopyResource(readable.0 as *mut _, source as *mut _);

        Ok(surface)
    }

    pub fn frame<'a>(&'a mut self, timeout: UINT) -> io::Result<Frame<'a>> {
        if self.output_texture {
            Ok(Frame::Texture(self.get_texture(timeout)?))
        } else {
            let width = self.width;
            let height = self.height;
            Ok(Frame::PixelBuffer(PixelBuffer::with_BGRA(
                self.get_pixelbuffer(timeout)?,
                width,
                height,
            )))
        }
    }

    fn get_pixelbuffer<'a>(&'a mut self, timeout: UINT) -> io::Result<&'a [u8]> {
        unsafe {
            // Release last frame.
            // No error checking needed because we don't care.
            // None of the errors crash anyway.
            let result = {
                if let Some(gdi_capturer) = &self.gdi_capturer {
                    match gdi_capturer.frame(&mut self.gdi_buffer) {
                        Ok(_) => {
                            crate::would_block_if_equal(
                                &mut self.saved_raw_data,
                                &self.gdi_buffer,
                            )?;
                            &self.gdi_buffer
                        }
                        Err(err) => {
                            return Err(io::Error::new(io::ErrorKind::Other, err.to_string()));
                        }
                    }
                } else {
                    self.release_frame()?;
                    let r = self.load_frame(timeout)?;
                    let rotate = match self.display.rotation() {
                        DXGI_MODE_ROTATION_IDENTITY | DXGI_MODE_ROTATION_UNSPECIFIED => kRotate0,
                        DXGI_MODE_ROTATION_ROTATE90 => kRotate90,
                        DXGI_MODE_ROTATION_ROTATE180 => kRotate180,
                        DXGI_MODE_ROTATION_ROTATE270 => kRotate270,
                        _ => {
                            return Err(io::Error::new(
                                io::ErrorKind::Other,
                                "Unknown rotation".to_string(),
                            ));
                        }
                    };
                    if rotate == kRotate0 {
                        slice::from_raw_parts(r.0, r.1 as usize * self.height)
                    } else {
                        self.rotated.resize(self.width * self.height * 4, 0);
                        crate::common::ARGBRotate(
                            r.0,
                            r.1,
                            self.rotated.as_mut_ptr(),
                            4 * self.width as i32,
                            if rotate == kRotate180 {
                                self.width
                            } else {
                                self.height
                            } as _,
                            if rotate != kRotate180 {
                                self.width
                            } else {
                                self.height
                            } as _,
                            rotate,
                        );
                        &self.rotated[..]
                    }
                }
            };
            Ok(result)
        }
    }

    fn get_texture(&mut self, timeout: UINT) -> io::Result<(*mut c_void, usize)> {
        unsafe {
            if self.duplication.0.is_null() {
                return Err(std::io::ErrorKind::AddrNotAvailable.into());
            }
            self.release_frame()?;
            let mut frame = ptr::null_mut();
            #[allow(invalid_value)]
            let mut info = mem::MaybeUninit::uninit().assume_init();

            wrap_hresult((*self.duplication.0).AcquireNextFrame(timeout, &mut info, &mut frame))?;
            self.frame_state = FrameState::Acquired;
            let frame = ComPtr(frame);

            if info.AccumulatedFrames == 0 || *info.LastPresentTime.QuadPart() == 0 {
                return Err(std::io::ErrorKind::WouldBlock.into());
            }

            let mut texture: *mut ID3D11Texture2D = ptr::null_mut();
            (*frame.0).QueryInterface(
                &IID_ID3D11Texture2D,
                &mut texture as *mut *mut _ as *mut *mut _,
            );
            let texture = ComPtr(texture);
            self.texture = texture;

            let mut frame_desc: D3D11_TEXTURE2D_DESC = mem::zeroed();
            (*self.texture.0).GetDesc(&mut frame_desc);
            if frame_desc.Format == DXGI_FORMAT_R16G16B16A16_FLOAT {
                let converted = self.tonemap(self.texture.0, &frame_desc)?;
                (*converted).AddRef();
                self.texture = ComPtr(converted);
            }

            let mut final_texture = self.texture.0 as *mut c_void;
            let mut rotation = match self.display.rotation() {
                DXGI_MODE_ROTATION_ROTATE90 => 90,
                DXGI_MODE_ROTATION_ROTATE180 => 180,
                DXGI_MODE_ROTATION_ROTATE270 => 270,
                _ => 0,
            };
            if rotation != 0
                && !self.texture.is_null()
                && !self.rotate.video_context.is_null()
                && !self.rotate.video_device.is_null()
                && !self.rotate.video_processor_enum.is_null()
                && !self.rotate.video_processor.is_null()
            {
                let mut desc: D3D11_TEXTURE2D_DESC = mem::zeroed();
                (*self.texture.0).GetDesc(&mut desc);
                if rotation == 90 || rotation == 270 {
                    let tmp = desc.Width;
                    desc.Width = desc.Height;
                    desc.Height = tmp;
                }
                if !self.rotate.texture.1 {
                    self.rotate.texture.1 = true;
                    let mut rotated_texture: *mut ID3D11Texture2D = ptr::null_mut();
                    desc.MiscFlags = D3D11_RESOURCE_MISC_SHARED;
                    (*self.device.0).CreateTexture2D(&desc, ptr::null(), &mut rotated_texture);
                    self.rotate.texture.0 = ComPtr(rotated_texture);
                }
                if !self.rotate.texture.0.is_null()
                    && desc.Width == self.width as u32
                    && desc.Height == self.height as u32
                {
                    let input_view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                        FourCC: 0,
                        ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                        Texture2D: D3D11_TEX2D_VPIV {
                            ArraySlice: 0,
                            MipSlice: 0,
                        },
                    };
                    let mut input_view = ptr::null_mut();
                    (*self.rotate.video_device.0).CreateVideoProcessorInputView(
                        self.texture.0 as *mut _,
                        self.rotate.video_processor_enum.0 as *mut _,
                        &input_view_desc,
                        &mut input_view,
                    );
                    if !input_view.is_null() {
                        let input_view = ComPtr(input_view);
                        let mut output_view_desc: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC =
                            mem::zeroed();
                        output_view_desc.ViewDimension = D3D11_VPOV_DIMENSION_TEXTURE2D;
                        output_view_desc.u.Texture2D_mut().MipSlice = 0;
                        let mut output_view = ptr::null_mut();
                        (*self.rotate.video_device.0).CreateVideoProcessorOutputView(
                            self.rotate.texture.0 .0 as *mut _,
                            self.rotate.video_processor_enum.0 as *mut _,
                            &output_view_desc,
                            &mut output_view,
                        );
                        if !output_view.is_null() {
                            let output_view = ComPtr(output_view);
                            let mut stream_data: D3D11_VIDEO_PROCESSOR_STREAM = mem::zeroed();
                            stream_data.Enable = TRUE;
                            stream_data.pInputSurface = input_view.0;
                            (*self.rotate.video_context.0).VideoProcessorBlt(
                                self.rotate.video_processor.0,
                                output_view.0,
                                0,
                                1,
                                &stream_data,
                            );
                            final_texture = self.rotate.texture.0 .0 as *mut c_void;
                            rotation = 0;
                        }
                    }
                }
            }
            Ok((final_texture, rotation))
        }
    }

    fn release_frame(&mut self) -> io::Result<()> {
        if self.duplication.is_null() {
            return Ok(());
        }
        let mut first_error = None;
        // Unmap before ReleaseFrame invalidates the desktop surface; use the same
        // order for staging surfaces. Cleanup advances Mapped -> Acquired -> Idle,
        // while Idle is a no-op. Advance state even on errors to avoid retrying
        // cleanup, but still attempt ReleaseFrame if unmapping fails.
        unsafe {
            if self.frame_state == FrameState::Mapped {
                let result = if self.fastlane {
                    wrap_hresult((*self.duplication.0).UnMapDesktopSurface())
                } else if !self.surface.is_null() {
                    wrap_hresult((*self.surface.0).Unmap())
                } else {
                    Ok(())
                };
                self.frame_state = FrameState::Acquired;
                if let Err(err) = result {
                    first_error = Some(err);
                }
            }
            if self.frame_state == FrameState::Acquired {
                let result = wrap_hresult((*self.duplication.0).ReleaseFrame());
                self.frame_state = FrameState::Idle;
                if first_error.is_none() {
                    if let Err(err) = result {
                        first_error = Some(err);
                    }
                }
            }
        }
        match first_error {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    pub fn device(&self) -> AdapterDevice {
        AdapterDevice {
            device: self.device.0 as _,
            vendor_id: self.adapter_desc1.VendorId,
            luid: ((self.adapter_desc1.AdapterLuid.HighPart as i64) << 32)
                | self.adapter_desc1.AdapterLuid.LowPart as i64,
        }
    }
}

impl Drop for Capturer {
    fn drop(&mut self) {
        if let Err(err) = self.release_frame() {
            eprintln!("DXGI frame cleanup failed: {err}");
        }
    }
}

pub struct Displays {
    factory: ComPtr<IDXGIFactory1>,
    adapter: ComPtr<IDXGIAdapter1>,
    /// Index of the CURRENT adapter.
    nadapter: UINT,
    /// Index of the NEXT display to fetch.
    ndisplay: UINT,
}

impl Displays {
    pub fn new() -> io::Result<Displays> {
        let mut factory = ptr::null_mut();
        wrap_hresult(unsafe { CreateDXGIFactory1(&IID_IDXGIFactory1, &mut factory) })?;

        let factory = factory as *mut IDXGIFactory1;
        let mut adapter = ptr::null_mut();
        unsafe {
            // On error, our adapter is null, so it's fine.
            (*factory).EnumAdapters1(0, &mut adapter);
        };

        Ok(Displays {
            factory: ComPtr(factory),
            adapter: ComPtr(adapter),
            nadapter: 0,
            ndisplay: 0,
        })
    }

    pub fn get_from_gdi() -> Vec<Display> {
        let mut all = Vec::new();
        let mut i: DWORD = 0;
        loop {
            #[allow(invalid_value)]
            let mut d: DISPLAY_DEVICEW = unsafe { std::mem::MaybeUninit::uninit().assume_init() };
            d.cb = std::mem::size_of::<DISPLAY_DEVICEW>() as _;
            let ok = unsafe { EnumDisplayDevicesW(std::ptr::null(), i, &mut d as _, 0) };
            if ok == FALSE {
                break;
            }
            i += 1;
            if 0 == (d.StateFlags & DISPLAY_DEVICE_ACTIVE)
                || (d.StateFlags & DISPLAY_DEVICE_MIRRORING_DRIVER) > 0
            {
                continue;
            }
            // let is_primary = (d.StateFlags & DISPLAY_DEVICE_PRIMARY_DEVICE) > 0;
            let mut disp = Display {
                inner: ComPtr(std::ptr::null_mut()),
                adapter: ComPtr(std::ptr::null_mut()),
                desc: unsafe { std::mem::zeroed() },
                gdi: true,
            };
            disp.desc.DeviceName = d.DeviceName;
            #[allow(invalid_value)]
            let mut m: DEVMODEW = unsafe { std::mem::MaybeUninit::uninit().assume_init() };
            m.dmSize = std::mem::size_of::<DEVMODEW>() as _;
            m.dmDriverExtra = 0;
            let ok = unsafe {
                EnumDisplaySettingsExW(
                    disp.desc.DeviceName.as_ptr(),
                    ENUM_CURRENT_SETTINGS,
                    &mut m as _,
                    0,
                )
            };
            if ok == FALSE {
                continue;
            }
            disp.desc.DesktopCoordinates.left = unsafe { m.u1.s2().dmPosition.x };
            disp.desc.DesktopCoordinates.top = unsafe { m.u1.s2().dmPosition.y };
            disp.desc.DesktopCoordinates.right =
                disp.desc.DesktopCoordinates.left + m.dmPelsWidth as i32;
            disp.desc.DesktopCoordinates.bottom =
                disp.desc.DesktopCoordinates.top + m.dmPelsHeight as i32;
            disp.desc.AttachedToDesktop = 1;
            all.push(disp);
        }
        all
    }

    // No Adapter => Some(None)
    // Non-Empty Adapter => Some(Some(OUTPUT))
    // End of Adapter => None
    fn read_and_invalidate(&mut self) -> Option<Option<Display>> {
        // If there is no adapter, there is nothing left for us to do.

        if self.adapter.is_null() {
            return Some(None);
        }

        // Otherwise, we get the next output of the current adapter.

        let output = unsafe {
            let mut output = ptr::null_mut();
            (*self.adapter.0).EnumOutputs(self.ndisplay, &mut output);
            ComPtr(output)
        };

        // If the current adapter is done, we free it.
        // We return None so the caller gets the next adapter and tries again.

        if output.is_null() {
            self.adapter = ComPtr(ptr::null_mut());
            return None;
        }

        // Advance to the next display.

        self.ndisplay += 1;

        // We get the display's details.

        let desc = unsafe {
            #[allow(invalid_value)]
            let mut desc = mem::MaybeUninit::uninit().assume_init();
            (*output.0).GetDesc(&mut desc);
            desc
        };

        // We cast it up to the version needed for desktop duplication.

        let mut inner: *mut IDXGIOutput1 = ptr::null_mut();
        unsafe {
            (*output.0).QueryInterface(&IID_IDXGIOutput1, &mut inner as *mut *mut _ as *mut *mut _);
        }

        // If it's null, we have an error.
        // So we act like the adapter is done.

        if inner.is_null() {
            self.adapter = ComPtr(ptr::null_mut());
            return None;
        }

        unsafe {
            (*self.adapter.0).AddRef();
        }

        Some(Some(Display {
            inner: ComPtr(inner),
            adapter: ComPtr(self.adapter.0),
            desc,
            gdi: false,
        }))
    }
}

impl Iterator for Displays {
    type Item = Display;
    fn next(&mut self) -> Option<Display> {
        if let Some(res) = self.read_and_invalidate() {
            res
        } else {
            // We need to replace the adapter.

            self.ndisplay = 0;
            self.nadapter += 1;

            self.adapter = unsafe {
                let mut adapter = ptr::null_mut();
                (*self.factory.0).EnumAdapters1(self.nadapter, &mut adapter);
                ComPtr(adapter)
            };

            if let Some(res) = self.read_and_invalidate() {
                res
            } else {
                // All subsequent adapters will also be empty.
                None
            }
        }
    }
}

pub struct Display {
    inner: ComPtr<IDXGIOutput1>,
    adapter: ComPtr<IDXGIAdapter1>,
    desc: DXGI_OUTPUT_DESC,
    gdi: bool,
}

// optimized for updated region
// https://github.com/dchapyshev/aspia/blob/master/source/base/desktop/win/dxgi_output_duplicator.cc
// rotation
// https://github.com/bryal/dxgcap-rs/blob/master/src/lib.rs

impl Display {
    pub fn width(&self) -> LONG {
        self.desc.DesktopCoordinates.right - self.desc.DesktopCoordinates.left
    }

    pub fn height(&self) -> LONG {
        self.desc.DesktopCoordinates.bottom - self.desc.DesktopCoordinates.top
    }

    pub fn attached_to_desktop(&self) -> bool {
        self.desc.AttachedToDesktop != 0
    }

    pub fn rotation(&self) -> DXGI_MODE_ROTATION {
        self.desc.Rotation
    }

    fn create_gdi(&self) -> Option<CapturerGDI> {
        if let Ok(res) = CapturerGDI::new(self.name(), self.width(), self.height()) {
            Some(res)
        } else {
            None
        }
    }

    pub fn hmonitor(&self) -> HMONITOR {
        self.desc.Monitor
    }

    pub fn name(&self) -> &[u16] {
        let s = &self.desc.DeviceName;
        let i = s.iter().position(|&x| x == 0).unwrap_or(s.len());
        &s[..i]
    }

    pub fn is_online(&self) -> bool {
        self.desc.AttachedToDesktop != 0
    }

    pub fn origin(&self) -> (LONG, LONG) {
        (
            self.desc.DesktopCoordinates.left,
            self.desc.DesktopCoordinates.top,
        )
    }

    #[cfg(feature = "vram")]
    pub fn adapter_luid(&self) -> Option<i64> {
        unsafe {
            if !self.adapter.is_null() {
                #[allow(invalid_value)]
                let mut adapter_desc1 = mem::MaybeUninit::uninit().assume_init();
                if wrap_hresult((*self.adapter.0).GetDesc1(&mut adapter_desc1)).is_ok() {
                    let luid = ((adapter_desc1.AdapterLuid.HighPart as i64) << 32)
                        | adapter_desc1.AdapterLuid.LowPart as i64;
                    return Some(luid);
                }
            }
            None
        }
    }
}

fn wrap_hresult(x: HRESULT) -> io::Result<()> {
    use std::io::ErrorKind::*;
    Err((match x {
        S_OK => return Ok(()),
        DXGI_ERROR_ACCESS_LOST | DXGI_ERROR_MODE_CHANGE_IN_PROGRESS => ConnectionReset,
        DXGI_ERROR_WAIT_TIMEOUT => TimedOut,
        DXGI_ERROR_INVALID_CALL => InvalidData,
        E_ACCESSDENIED => PermissionDenied,
        DXGI_ERROR_UNSUPPORTED => ConnectionRefused,
        DXGI_ERROR_NOT_CURRENTLY_AVAILABLE => Interrupted,
        DXGI_ERROR_SESSION_DISCONNECTED => ConnectionAborted,
        E_INVALIDARG => InvalidInput,
        _ => {
            // 0x8000ffff https://www.auslogics.com/en/articles/windows-10-update-error-0x8000ffff-fixed/
            return Err(io::Error::new(Other, format!("Error code: {:#X}", x)));
        }
    })
    .into())
}

struct Rotate {
    video_context: ComPtr<ID3D11VideoContext>,
    video_device: ComPtr<ID3D11VideoDevice>,
    video_processor_enum: ComPtr<ID3D11VideoProcessorEnumerator>,
    video_processor: ComPtr<ID3D11VideoProcessor>,
    texture: (ComPtr<ID3D11Texture2D>, bool),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_output_retries_only_transient_hresults() {
        assert!(is_retryable_duplicate_error(E_ACCESSDENIED));
        assert!(is_retryable_duplicate_error(
            DXGI_ERROR_NOT_CURRENTLY_AVAILABLE
        ));
        assert!(is_retryable_duplicate_error(DXGI_ERROR_ACCESS_LOST));
        assert!(is_retryable_duplicate_error(
            DXGI_ERROR_MODE_CHANGE_IN_PROGRESS
        ));

        assert!(!is_retryable_duplicate_error(S_OK));
        assert!(!is_retryable_duplicate_error(DXGI_ERROR_UNSUPPORTED));
        assert!(!is_retryable_duplicate_error(
            DXGI_ERROR_SESSION_DISCONNECTED
        ));
        assert!(!is_retryable_duplicate_error(E_INVALIDARG));
    }

    #[test]
    fn duplicate_output_backoff_and_retry_window_bound_retries() {
        assert_eq!(duplicate_output_retry_delay(0), Duration::from_millis(50));
        assert!(duplicate_output_retry_delay(5) > duplicate_output_retry_delay(0));
        assert_eq!(
            duplicate_output_retry_delay(100),
            Duration::from_millis(500)
        );
        assert!(should_continue_duplicate_retry(
            E_ACCESSDENIED,
            Duration::from_secs(2)
        ));
        assert!(!should_continue_duplicate_retry(
            E_ACCESSDENIED,
            DUPLICATE_OUTPUT_RETRY_WINDOW
        ));
        assert!(!should_continue_duplicate_retry(
            DXGI_ERROR_UNSUPPORTED,
            Duration::from_millis(0)
        ));
    }

    #[test]
    fn geometry_change_during_retry_adopts_new_size() {
        let mut current = DisplayGeometry {
            origin: (0, 0),
            width: 3840,
            height: 2160,
        };
        let same = current;
        assert!(!adopt_display_geometry(&mut current, same));

        let switched = DisplayGeometry {
            origin: (0, 0),
            width: 1920,
            height: 1080,
        };
        assert!(adopt_display_geometry(&mut current, switched));
        assert_eq!(current, switched);
    }

    #[test]
    fn mode_change_in_progress_maps_to_connection_reset() {
        let err = wrap_hresult(DXGI_ERROR_MODE_CHANGE_IN_PROGRESS).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::ConnectionReset);
    }
}
