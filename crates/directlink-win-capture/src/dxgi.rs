use std::sync::Arc;

use directlink_core::{
    CaptureMode, CapturedFrame, CoreError, DirtyRect, FrameCapturer, PixelFormat,
};
use directlink_proto::MonitorDescriptor;
use directlink_win_gpu::{upright_size, D3d11DeviceManager, Nv12Picture, Nv12Pool, VideoConverter};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Texture2D, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT,
    DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIFactory1, IDXGIOutput1, IDXGIOutput5, IDXGIOutputDuplication,
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
};
use windows::Win32::Graphics::Gdi::{
    EnumDisplaySettingsW, GetMonitorInfoW, DEVMODEW, ENUM_CURRENT_SETTINGS, HMONITOR,
    MONITORINFOEXW,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows_core::{Interface, PCWSTR};

use crate::error::CaptureError;
use crate::scale::{convert_and_scale, fit_even, rotate_bgra, SourceFormat};

/// Captured BGRA8 frame ready for real-time encoding & preview (including dirty rects).
#[derive(Debug, Clone)]
pub struct CapturedBgraFrame {
    pub monitor_id: u8,
    pub sequence: u64,
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
    pub dirty_rects: Vec<DirtyRect>,
}

/// Captured desktop, in video memory when the GPU could prepare it there.
#[derive(Debug, Clone)]
pub enum DesktopFrame {
    Cpu(CapturedBgraFrame),
    Gpu(Arc<Nv12Picture>),
}

impl CapturedBgraFrame {
    /// Generate a deterministic desktop-style test-pattern frame (clean solid bands + moving box)
    /// that compresses naturally with RLE tile coding for headless/CI verification.
    pub fn synthetic_test_pattern(width: u32, height: u32, frame_num: u64) -> Self {
        let mut bgra = Vec::with_capacity((width as usize) * (height as usize) * 4);
        let box_x = ((frame_num.wrapping_mul(12)) % u64::from(width.max(40).saturating_sub(32))) as u32;
        let box_y = ((frame_num.wrapping_mul(6)) % u64::from(height.max(40).saturating_sub(32))) as u32;
        for y in 0..height {
            let band = if y < height / 3 {
                [46u8, 34, 24, 255]
            } else if y < (height * 2) / 3 {
                [58u8, 42, 30, 255]
            } else {
                [40u8, 30, 22, 255]
            };
            for x in 0..width {
                let in_box = x >= box_x && x < box_x + 32 && y >= box_y && y < box_y + 32;
                let px = if in_box {
                    [255u8, 195, 90, 255]
                } else {
                    band
                };
                bgra.extend_from_slice(&px);
            }
        }
        Self {
            monitor_id: 0,
            sequence: frame_num,
            width,
            height,
            bgra,
            dirty_rects: vec![DirtyRect {
                left: 0,
                top: 0,
                right: width as i32,
                bottom: height as i32,
            }],
        }
    }
}

/// Helper translating `DXGI_ERROR_ACCESS_LOST` into `CoreError::SecureDesktopActive`.
pub fn classify_duplication_hr(code: i32) -> Result<(), CoreError> {
    if code == DXGI_ERROR_ACCESS_LOST.0 {
        Err(CoreError::SecureDesktopActive)
    } else if code == 0 {
        Ok(())
    } else {
        Err(CoreError::DeviceLost(format!("DXGI HRESULT 0x{code:08x}")))
    }
}

/// Enumerate all active Windows monitors into DirectLink's unified `DisplayTopology` descriptors.
pub fn enumerate_dxgi_monitors() -> Result<Vec<MonitorDescriptor>, CaptureError> {
    // SAFETY: CreateDXGIFactory1 initializes a valid DXGI factory.
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };
    let mut monitors = Vec::new();
    let mut monitor_id = 0u8;

    let mut adapter_idx = 0u32;
    loop {
        // SAFETY: EnumAdapters1 returns DXGI_ERROR_NOT_FOUND once exhausted.
        let adapter = match unsafe { factory.EnumAdapters1(adapter_idx) } {
            Ok(a) => a,
            Err(_) => break,
        };
        adapter_idx += 1;

        let mut out_idx = 0u32;
        loop {
            // SAFETY: EnumOutputs returns DXGI_ERROR_NOT_FOUND once exhausted.
            let output = match unsafe { adapter.EnumOutputs(out_idx) } {
                Ok(o) => o,
                Err(_) => break,
            };
            out_idx += 1;

            // SAFETY: GetDesc populates DXGI_OUTPUT_DESC cleanly.
            let desc = match unsafe { output.GetDesc() } {
                Ok(d) => d,
                Err(_) => continue,
            };
            if !desc.AttachedToDesktop.as_bool() {
                continue;
            }
            let r = desc.DesktopCoordinates;
            let width = r.right.saturating_sub(r.left).max(0) as u32;
            let height = r.bottom.saturating_sub(r.top).max(0) as u32;
            if width == 0 || height == 0 {
                continue;
            }

            let name_len = desc
                .DeviceName
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(desc.DeviceName.len());
            let name = String::from_utf16_lossy(&desc.DeviceName[..name_len]);

            let mut primary = monitor_id == 0;
            let mut mi = MONITORINFOEXW::default();
            mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
            // SAFETY: `mi.monitorInfo.cbSize` is set accurately for GetMonitorInfoW.
            if unsafe { GetMonitorInfoW(desc.Monitor, &mut mi.monitorInfo) }.as_bool() {
                primary = (mi.monitorInfo.dwFlags & 1) != 0;
            }

            monitors.push(MonitorDescriptor {
                monitor_id,
                name,
                left: r.left,
                top: r.top,
                width,
                height,
                dpi: monitor_dpi(desc.Monitor),
                refresh_hz_millihz: refresh_millihertz(&desc.DeviceName),
                hdr_capable: false,
                primary,
                virtual_display: false,
            });
            monitor_id = monitor_id.saturating_add(1);
        }
    }
    Ok(monitors)
}

fn monitor_dpi(monitor: HMONITOR) -> u32 {
    let (mut x, mut y) = (96, 96);
    // SAFETY: `monitor` comes from DXGI and the out pointers are valid.
    unsafe {
        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y);
    }
    x
}

fn refresh_millihertz(device_name: &[u16; 32]) -> u32 {
    let mut mode = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // SAFETY: `device_name` is the null-terminated name from DXGI, and `dmSize` is set.
    let ok = unsafe {
        EnumDisplaySettingsW(PCWSTR(device_name.as_ptr()), ENUM_CURRENT_SETTINGS, &mut mode)
    };
    // 0 and 1 mean "hardware default".
    if ok.as_bool() && mode.dmDisplayFrequency > 1 {
        mode.dmDisplayFrequency * 1000
    } else {
        60_000
    }
}

/// Convert raw DXGI `RECT` slices into core `DirtyRect` structs.
pub fn rects_to_dirty(rects: &[RECT]) -> Vec<DirtyRect> {
    rects
        .iter()
        .map(|r| DirtyRect {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        })
        .collect()
}

/// Event-driven DXGI Desktop Duplication capturer supporting dirty-rect 0-FPS idle drop,
/// HDR format negotiation, and graceful Secure Desktop (`DXGI_ERROR_ACCESS_LOST`) recovery.
pub struct DxgiDesktopCapturer {
    mgr: D3d11DeviceManager,
    monitor_id: u8,
    dupl: Option<IDXGIOutputDuplication>,
    staging: Option<ID3D11Texture2D>,
    width: u32,
    height: u32,
    sequence: u64,
    in_secure_desktop: bool,
    /// Buffer reused for the next frame, which saves allocating megabytes per frame.
    spare: Vec<u8>,
    /// `DXGI_MODE_ROTATION` of the monitor.
    rotation: u32,
    converter: Option<VideoConverter>,
    pool: Nv12Pool,
    /// Set when converting on the GPU failed.
    gpu_broken: bool,
}

impl DxgiDesktopCapturer {
    pub fn new(mgr: D3d11DeviceManager, monitor_id: u8) -> Result<Self, CaptureError> {
        let mut cap = Self {
            mgr,
            monitor_id,
            dupl: None,
            staging: None,
            width: 0,
            height: 0,
            sequence: 0,
            in_secure_desktop: false,
            spare: Vec::new(),
            rotation: 1,
            converter: None,
            pool: Nv12Pool::default(),
            gpu_broken: false,
        };
        let _ = cap.try_reinit_duplication();
        Ok(cap)
    }

    /// Create a DXGI capturer bound explicitly to the exact `IDXGIAdapter1` owning `monitor_id`
    /// (critical for Optimus / hybrid-GPU laptops where default device != display adapter).
    pub fn for_monitor(monitor_id: u8) -> Result<Self, CaptureError> {
        // SAFETY: Valid DXGI factory creation.
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };
        let mut seen = 0u8;
        let mut adapter_idx = 0u32;
        loop {
            // SAFETY: Safe adapter enumeration.
            let adapter = match unsafe { factory.EnumAdapters1(adapter_idx) } {
                Ok(a) => a,
                Err(_) => break,
            };
            adapter_idx += 1;
            let mut out_idx = 0u32;
            loop {
                // SAFETY: Safe output enumeration.
                let output = match unsafe { adapter.EnumOutputs(out_idx) } {
                    Ok(o) => o,
                    Err(_) => break,
                };
                out_idx += 1;
                // SAFETY: Querying output descriptor.
                let Ok(desc) = (unsafe { output.GetDesc() }) else {
                    continue;
                };
                if !desc.AttachedToDesktop.as_bool() {
                    continue;
                }
                if seen == monitor_id {
                    let mgr = D3d11DeviceManager::for_adapter(&adapter)
                        .or_else(|_| D3d11DeviceManager::new(true))
                        .map_err(|_| CaptureError::MonitorNotFound(monitor_id))?;
                    return Self::new(mgr, monitor_id);
                }
                seen = seen.saturating_add(1);
            }
        }
        Err(CaptureError::MonitorNotFound(monitor_id))
    }

    /// Return a finished frame's pixel buffer for reuse.
    pub fn recycle(&mut self, buffer: Vec<u8>) {
        self.spare = buffer;
    }

    pub fn is_secure_desktop(&self) -> bool {
        self.in_secure_desktop
    }

    /// Like [`Self::acquire_frame`], always in main memory.
    pub fn acquire_bgra_frame(
        &mut self,
        timeout_ms: u32,
        max_width: u32,
        max_height: u32,
    ) -> Result<Option<CapturedBgraFrame>, CoreError> {
        Ok(match self.acquire_frame(timeout_ms, max_width, max_height, false)? {
            Some(DesktopFrame::Cpu(f)) => Some(f),
            _ => None,
        })
    }

    fn convert_on_gpu(&mut self, tex: &ID3D11Texture2D, w: u32, h: u32) -> Option<Arc<Nv12Picture>> {
        if self.converter.is_none() {
            self.converter = Some(VideoConverter::new(self.mgr.clone()).ok()?);
        }
        let out = self.pool.take(&self.mgr, w, h).ok()?;
        self.converter.as_ref()?.desktop_to_nv12(tex, self.rotation, &out).ok()?;
        Some(out)
    }

    /// Wait for the desktop to change, then scale it to fit `(max_width, max_height)`. With `gpu`,
    /// the picture stays in video memory if the GPU can do that.
    pub fn acquire_frame(
        &mut self,
        timeout_ms: u32,
        max_width: u32,
        max_height: u32,
        gpu: bool,
    ) -> Result<Option<DesktopFrame>, CoreError> {
        if self.dupl.is_none() {
            if let Err(CaptureError::SecureDesktopActive) = self.try_reinit_duplication() {
                return Err(CoreError::SecureDesktopActive);
            }
        }
        let Some(ref dupl) = self.dupl else {
            return Err(CoreError::SecureDesktopActive);
        };

        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource = None;
        // SAFETY: Valid stack out pointers for AcquireNextFrame.
        let hr = unsafe { dupl.AcquireNextFrame(timeout_ms, &mut frame_info, &mut resource) };
        match hr {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(None),
            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                self.dupl = None;
                self.staging = None;
                self.in_secure_desktop = true;
                return Err(CoreError::SecureDesktopActive);
            }
            Err(e) => return Err(CoreError::DeviceLost(e.to_string())),
        }

        let mut dirty_rects = Vec::new();
        if frame_info.TotalMetadataBufferSize > 0 {
            let mut raw = vec![
                RECT::default();
                (frame_info.TotalMetadataBufferSize as usize) / std::mem::size_of::<RECT>() + 1
            ];
            let mut req_bytes = 0u32;
            // SAFETY: Byte capacity matches allocated Vec<RECT>.
            if unsafe {
                dupl.GetFrameDirtyRects(
                    (raw.len() * std::mem::size_of::<RECT>()) as u32,
                    raw.as_mut_ptr(),
                    &mut req_bytes,
                )
            }
            .is_ok()
            {
                let count = (req_bytes as usize) / std::mem::size_of::<RECT>();
                dirty_rects = rects_to_dirty(&raw[..count.min(raw.len())]);
            }
        }

        // LastPresentTime is zero when only the pointer moved, which the image does not include, and
        // for the first frame after starting, which is black.
        if frame_info.LastPresentTime == 0 {
            // SAFETY: Balanced ReleaseFrame.
            unsafe {
                let _ = dupl.ReleaseFrame();
            }
            return Ok(None);
        }

        let Some(res) = resource else {
            // SAFETY: Balanced ReleaseFrame.
            unsafe {
                let _ = dupl.ReleaseFrame();
            }
            return Ok(None);
        };

        let Ok(tex) = res.cast::<ID3D11Texture2D>() else {
            // SAFETY: Balanced ReleaseFrame.
            unsafe {
                let _ = dupl.ReleaseFrame();
            }
            return Ok(None);
        };

        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: Valid COM pointer querying texture descriptor.
        unsafe {
            tex.GetDesc(&mut desc);
        }

        let is_supported_fmt = desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM
            || desc.Format == DXGI_FORMAT_R10G10B10A2_UNORM
            || desc.Format == DXGI_FORMAT_R16G16B16A16_FLOAT;
        if !is_supported_fmt {
            // SAFETY: Balanced ReleaseFrame for unsupported format.
            unsafe {
                let _ = dupl.ReleaseFrame();
            }
            return Err(CoreError::DeviceLost(format!(
                "unsupported DXGI duplication format: {:?}",
                desc.Format
            )));
        }

        let (up_w, up_h) = upright_size(desc.Width, desc.Height, self.rotation);
        let (out_w, out_h) = fit_even(up_w, up_h, max_width, max_height);
        if gpu && !self.gpu_broken && !self.mgr.is_warp() {
            let dupl = dupl.clone();
            let picture = self.convert_on_gpu(&tex, out_w, out_h);
            if let Some(picture) = picture {
                // SAFETY: Balanced ReleaseFrame. The draws reading the frame are already queued.
                unsafe {
                    self.mgr.context().Flush();
                    let _ = dupl.ReleaseFrame();
                }
                self.sequence = self.sequence.saturating_add(1);
                return Ok(Some(DesktopFrame::Gpu(picture)));
            }
            self.gpu_broken = true;
        }
        let Some(ref dupl) = self.dupl else {
            return Err(CoreError::SecureDesktopActive);
        };

        let need_new_staging = match self.staging.as_ref() {
            Some(s) => {
                let mut sd = D3D11_TEXTURE2D_DESC::default();
                // SAFETY: Reading staging descriptor.
                unsafe {
                    s.GetDesc(&mut sd);
                }
                sd.Width != desc.Width || sd.Height != desc.Height || sd.Format != desc.Format
            }
            None => true,
        };
        if need_new_staging {
            let sd = D3D11_TEXTURE2D_DESC {
                Width: desc.Width,
                Height: desc.Height,
                MipLevels: 1,
                ArraySize: 1,
                Format: desc.Format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                ..Default::default()
            };
            let mut st = None;
            // SAFETY: Valid staging descriptor matching source format.
            if unsafe { self.mgr.device().CreateTexture2D(&sd, None, Some(&mut st)) }.is_err() {
                unsafe {
                    let _ = dupl.ReleaseFrame();
                }
                return Err(CoreError::DeviceLost("failed to allocate staging texture".into()));
            }
            self.staging = st;
        }

        let Some(ref staging) = self.staging else {
            unsafe {
                let _ = dupl.ReleaseFrame();
            }
            return Ok(None);
        };

        let ctx = self.mgr.context();
        // SAFETY: Copy desktop resource to staging texture and immediately release desktop frame.
        unsafe {
            ctx.CopyResource(staging, &tex);
            let _ = dupl.ReleaseFrame();
        }

        let (raw_w, raw_h) = upright_size(out_w, out_h, self.rotation);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: Mapping staging texture for CPU read after CopyResource.
        if unsafe { ctx.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }.is_err() {
            return Ok(None);
        }
        let format = if desc.Format == DXGI_FORMAT_R10G10B10A2_UNORM {
            SourceFormat::Rgb10A2
        } else if desc.Format == DXGI_FORMAT_R16G16B16A16_FLOAT {
            SourceFormat::RgbaF16
        } else {
            SourceFormat::Bgra8
        };
        let mut out_bgra = std::mem::take(&mut self.spare);
        // SAFETY: A mapped staging texture is `Height` rows of `RowPitch` bytes until Unmap.
        unsafe {
            let src = std::slice::from_raw_parts(
                mapped.pData.cast::<u8>(),
                mapped.RowPitch as usize * desc.Height as usize,
            );
            convert_and_scale(
                src,
                mapped.RowPitch as usize,
                format,
                desc.Width as usize,
                desc.Height as usize,
                raw_w as usize,
                raw_h as usize,
                &mut out_bgra,
            );
            ctx.Unmap(staging, 0);
        }
        if self.rotation > 1 {
            out_bgra = rotate_bgra(&out_bgra, raw_w as usize, raw_h as usize, self.rotation);
        }
        self.sequence = self.sequence.saturating_add(1);
        Ok(Some(DesktopFrame::Cpu(CapturedBgraFrame {
            monitor_id: self.monitor_id,
            sequence: self.sequence,
            width: out_w,
            height: out_h,
            bgra: out_bgra,
            dirty_rects,
        })))
    }

    /// (Re-)create the `IDXGIOutputDuplication` interface for `self.monitor_id`.
    pub fn try_reinit_duplication(&mut self) -> Result<(), CaptureError> {
        // SAFETY: Valid DXGI factory creation.
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };
        let mut seen = 0u8;
        let mut adapter_idx = 0u32;

        loop {
            // SAFETY: Safe DXGI adapter enumeration.
            let adapter = match unsafe { factory.EnumAdapters1(adapter_idx) } {
                Ok(a) => a,
                Err(_) => break,
            };
            adapter_idx += 1;

            let mut out_idx = 0u32;
            loop {
                // SAFETY: Safe DXGI output enumeration.
                let output = match unsafe { adapter.EnumOutputs(out_idx) } {
                    Ok(o) => o,
                    Err(_) => break,
                };
                out_idx += 1;

                // SAFETY: Querying output descriptor.
                let Ok(desc) = (unsafe { output.GetDesc() }) else {
                    continue;
                };
                if !desc.AttachedToDesktop.as_bool() {
                    continue;
                }
                if seen == self.monitor_id {
                    self.width = desc
                        .DesktopCoordinates
                        .right
                        .saturating_sub(desc.DesktopCoordinates.left)
                        .max(0) as u32;
                    self.height = desc
                        .DesktopCoordinates
                        .bottom
                        .saturating_sub(desc.DesktopCoordinates.top)
                        .max(0) as u32;

                    // Request BGRA8 first for lowest-overhead desktop duplication; accept 10-bit/HDR gracefully.
                    let formats = [
                        DXGI_FORMAT_B8G8R8A8_UNORM,
                        DXGI_FORMAT_R10G10B10A2_UNORM,
                        DXGI_FORMAT_R16G16B16A16_FLOAT,
                    ];

                    let dupl = if let Ok(out5) = output.cast::<IDXGIOutput5>() {
                        // SAFETY: DuplicateOutput1 receives valid D3D11 device and format slice.
                        unsafe { out5.DuplicateOutput1(self.mgr.device(), 0, &formats) }.or_else(
                            |_| {
                                let out1: IDXGIOutput1 = output.cast()?;
                                // SAFETY: Fallback to standard DuplicateOutput if DuplicateOutput1 fails.
                                unsafe { out1.DuplicateOutput(self.mgr.device()) }
                            },
                        )
                    } else {
                        let out1: IDXGIOutput1 = output.cast()?;
                        // SAFETY: DuplicateOutput receives valid D3D11 device.
                        unsafe { out1.DuplicateOutput(self.mgr.device()) }
                    };

                    match dupl {
                        Ok(d) => {
                            // SAFETY: Plain query on the new interface.
                            self.rotation = unsafe { d.GetDesc() }.Rotation.0 as u32;
                            self.dupl = Some(d);
                            self.in_secure_desktop = false;
                            return Ok(());
                        }
                        Err(e) => {
                            if e.code() == DXGI_ERROR_ACCESS_LOST {
                                self.in_secure_desktop = true;
                                return Err(CaptureError::SecureDesktopActive);
                            }
                            return Err(CaptureError::Win32(e));
                        }
                    }
                }
                seen = seen.saturating_add(1);
            }
        }
        Err(CaptureError::MonitorNotFound(self.monitor_id))
    }
}

impl FrameCapturer for DxgiDesktopCapturer {
    fn mode(&self) -> CaptureMode {
        CaptureMode::DisplayDuplication {
            monitor_id: self.monitor_id,
        }
    }

    fn acquire_next_frame(&mut self, timeout_ms: u32) -> Result<Option<CapturedFrame>, CoreError> {
        if self.dupl.is_none() {
            if let Err(CaptureError::SecureDesktopActive) = self.try_reinit_duplication() {
                return Err(CoreError::SecureDesktopActive);
            }
        }
        let Some(ref dupl) = self.dupl else {
            return Err(CoreError::SecureDesktopActive);
        };

        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource = None;
        // SAFETY: Valid stack output pointers for AcquireNextFrame.
        let hr = unsafe { dupl.AcquireNextFrame(timeout_ms, &mut frame_info, &mut resource) };
        match hr {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(None),
            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                self.dupl = None;
                self.in_secure_desktop = true;
                return Err(CoreError::SecureDesktopActive);
            }
            Err(e) => return Err(CoreError::DeviceLost(e.to_string())),
        }

        // Retrieve dirty rectangles for 0-FPS static idle detection & encoder ROI hints.
        let mut dirty_rects = Vec::new();
        if frame_info.TotalMetadataBufferSize > 0 {
            let mut raw = vec![RECT::default(); (frame_info.TotalMetadataBufferSize as usize) / std::mem::size_of::<RECT>() + 1];
            let mut req_bytes = 0u32;
            // SAFETY: Buffer size matches byte capacity of `raw`.
            if unsafe {
                dupl.GetFrameDirtyRects(
                    (raw.len() * std::mem::size_of::<RECT>()) as u32,
                    raw.as_mut_ptr(),
                    &mut req_bytes,
                )
            }
            .is_ok()
            {
                let count = (req_bytes as usize) / std::mem::size_of::<RECT>();
                dirty_rects = rects_to_dirty(&raw[..count.min(raw.len())]);
            }
        }

        // 0-FPS static idle pause: zero dirty rects and no cursor update -> skip encoding.
        if dirty_rects.is_empty() && frame_info.LastMouseUpdateTime == 0 {
            // SAFETY: Releasing the acquired desktop frame immediately.
            unsafe {
                let _ = dupl.ReleaseFrame();
            }
            return Ok(None);
        }

        self.sequence = self.sequence.saturating_add(1);
        Ok(Some(CapturedFrame {
            monitor_id: self.monitor_id,
            sequence: self.sequence,
            timestamp_us: 0,
            width: self.width,
            height: self.height,
            format: PixelFormat::Bgra8,
            dirty_rects,
            gpu_surface_slot: 0,
        }))
    }

    fn release_frame(&mut self, _slot: usize) -> Result<(), CoreError> {
        if let Some(ref dupl) = self.dupl {
            // SAFETY: Matching ReleaseFrame for prior AcquireNextFrame.
            unsafe {
                let _ = dupl.ReleaseFrame();
            }
        }
        Ok(())
    }
}
