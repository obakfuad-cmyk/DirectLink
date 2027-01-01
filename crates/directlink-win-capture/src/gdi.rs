//! Win32 GDI `BitBlt` fallback desktop capturer + `HybridDesktopCapturer` (DXGI-first with
//! automatic, zero-downtime GDI fallback on Optimus laptops, HDR quirk drivers, or RDP).

use std::time::{Duration, Instant};

use directlink_core::{CoreError, DirtyRect};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GdiFlush, GetDC, ReleaseDC,
    SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ,
    SRCCOPY,
};
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};

use crate::dxgi::{enumerate_dxgi_monitors, CapturedBgraFrame, DesktopFrame, DxgiDesktopCapturer};
use crate::error::CaptureError;
use crate::scale::{convert_and_scale, fit_even, SourceFormat};

/// Always-available Win32 GDI `BitBlt` desktop capturer targeting any monitor rectangle.
pub struct GdiDesktopCapturer {
    monitor_id: u8,
    left: i32,
    top: i32,
    src_w: u32,
    src_h: u32,
    screen_dc: HDC,
    mem_dc: HDC,
    dib: HBITMAP,
    old_obj: HGDIOBJ,
    bits_ptr: *mut u8,
    sequence: u64,
}

// SAFETY: `GdiDesktopCapturer` owns its GDI handles exclusively and is only used from a single capture thread (`&mut self`).
unsafe impl Send for GdiDesktopCapturer {}

impl GdiDesktopCapturer {
    pub fn new(monitor_id: u8) -> Result<Self, CaptureError> {
        let (left, top, src_w, src_h) = Self::resolve_monitor_rect(monitor_id);
        Self::create_with_rect(monitor_id, left, top, src_w, src_h)
    }

    fn resolve_monitor_rect(monitor_id: u8) -> (i32, i32, u32, u32) {
        if let Ok(monitors) = enumerate_dxgi_monitors() {
            if let Some(m) = monitors
                .iter()
                .find(|m| m.monitor_id == monitor_id)
                .or_else(|| monitors.iter().find(|m| m.primary))
                .or_else(|| monitors.first())
            {
                return (m.left, m.top, m.width.max(16), m.height.max(16));
            }
        }
        // SAFETY: Standard Win32 system metrics query.
        unsafe {
            let w = GetSystemMetrics(SM_CXSCREEN).max(16) as u32;
            let h = GetSystemMetrics(SM_CYSCREEN).max(16) as u32;
            (0, 0, w, h)
        }
    }

    fn create_with_rect(
        monitor_id: u8,
        left: i32,
        top: i32,
        src_w: u32,
        src_h: u32,
    ) -> Result<Self, CaptureError> {
        // SAFETY: Standard Win32 GDI compatible DC and top-down 32-bit BGRA DIB section creation.
        unsafe {
            let screen_dc = GetDC(None);
            if screen_dc.0.is_null() {
                return Err(CaptureError::MonitorNotFound(monitor_id));
            }
            let mem_dc = CreateCompatibleDC(screen_dc);
            if mem_dc.0.is_null() {
                let _ = ReleaseDC(None, screen_dc);
                return Err(CaptureError::MonitorNotFound(monitor_id));
            }
            let bi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: src_w as i32,
                    biHeight: -(src_h as i32), // top-down DIB
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
            let dib = match CreateDIBSection(screen_dc, &bi, DIB_RGB_COLORS, &mut bits, None, 0) {
                Ok(h) => h,
                Err(e) => {
                    let _ = DeleteDC(mem_dc);
                    let _ = ReleaseDC(None, screen_dc);
                    return Err(CaptureError::Win32(e));
                }
            };
            if bits.is_null() {
                let _ = DeleteObject(dib);
                let _ = DeleteDC(mem_dc);
                let _ = ReleaseDC(None, screen_dc);
                return Err(CaptureError::MonitorNotFound(monitor_id));
            }
            let old_obj = SelectObject(mem_dc, dib);
            Ok(Self {
                monitor_id,
                left,
                top,
                src_w,
                src_h,
                screen_dc,
                mem_dc,
                dib,
                old_obj,
                bits_ptr: bits.cast::<u8>(),
                sequence: 0,
            })
        }
    }

    pub fn set_monitor(&mut self, monitor_id: u8) -> Result<(), CaptureError> {
        let (left, top, src_w, src_h) = Self::resolve_monitor_rect(monitor_id);
        if left == self.left && top == self.top && src_w == self.src_w && src_h == self.src_h {
            self.monitor_id = monitor_id;
            return Ok(());
        }
        let fresh = Self::create_with_rect(monitor_id, left, top, src_w, src_h)?;
        *self = fresh;
        Ok(())
    }

    pub fn capture_bgra_frame(
        &mut self,
        max_width: u32,
        max_height: u32,
    ) -> Result<CapturedBgraFrame, CoreError> {
        // SAFETY: `mem_dc` selects a valid top-down 32-bit DIB of size `src_w * src_h * 4`.
        let ok = unsafe {
            BitBlt(
                self.mem_dc,
                0,
                0,
                self.src_w as i32,
                self.src_h as i32,
                self.screen_dc,
                self.left,
                self.top,
                SRCCOPY,
            )
        };
        if ok.is_err() {
            return Err(CoreError::DeviceLost("GDI BitBlt failed".into()));
        }

        let (out_w, out_h) = fit_even(self.src_w, self.src_h, max_width, max_height);
        let (sw, sh) = (self.src_w as usize, self.src_h as usize);
        let mut out_bgra = Vec::new();
        // SAFETY: `bits_ptr` points to `sw * sh * 4` valid bytes inside our live DIB section, and
        // GdiFlush makes sure BitBlt has finished writing them.
        unsafe {
            let _ = GdiFlush();
            let src = std::slice::from_raw_parts(self.bits_ptr, sw * sh * 4);
            convert_and_scale(
                src,
                sw * 4,
                SourceFormat::Bgra8,
                sw,
                sh,
                out_w as usize,
                out_h as usize,
                &mut out_bgra,
            );
        }
        self.sequence = self.sequence.saturating_add(1);
        Ok(CapturedBgraFrame {
            monitor_id: self.monitor_id,
            sequence: self.sequence,
            width: out_w,
            height: out_h,
            bgra: out_bgra,
            dirty_rects: vec![DirtyRect {
                left: 0,
                top: 0,
                right: out_w as i32,
                bottom: out_h as i32,
            }],
        })
    }
}

impl Drop for GdiDesktopCapturer {
    fn drop(&mut self) {
        // SAFETY: Restore previous GDI object and free all owned DC/DIB handles in reverse order.
        unsafe {
            if !self.mem_dc.0.is_null() {
                if !self.old_obj.0.is_null() {
                    let _ = SelectObject(self.mem_dc, self.old_obj);
                }
                let _ = DeleteObject(self.dib);
                let _ = DeleteDC(self.mem_dc);
            }
            if !self.screen_dc.0.is_null() {
                let _ = ReleaseDC(None, self.screen_dc);
            }
        }
    }
}

/// Automatic DXGI-first capturer with seamless Win32 GDI `BitBlt` fallback so hosts
/// ALWAYS produce a real desktop image (including Optimus laptops, HDR, RDP, and static desktops).
pub struct HybridDesktopCapturer {
    monitor_id: u8,
    dxgi: Option<DxgiDesktopCapturer>,
    gdi: Option<GdiDesktopCapturer>,
    using_gdi: bool,
    dxgi_got_frame: bool,
    dxgi_start: Instant,
    next_dxgi_retry: Instant,
    next_gdi_frame: Instant,
}

impl HybridDesktopCapturer {
    pub fn new(monitor_id: u8) -> Self {
        let dxgi = DxgiDesktopCapturer::for_monitor(monitor_id).ok();
        let gdi = GdiDesktopCapturer::new(monitor_id).ok();
        let using_gdi = dxgi.is_none();
        Self {
            monitor_id,
            dxgi,
            gdi,
            using_gdi,
            dxgi_got_frame: false,
            dxgi_start: Instant::now(),
            next_dxgi_retry: Instant::now() + Duration::from_secs(5),
            next_gdi_frame: Instant::now(),
        }
    }

    pub fn backend_name(&self) -> &'static str {
        if self.using_gdi {
            "GDI"
        } else {
            "DXGI"
        }
    }

    pub fn monitor_id(&self) -> u8 {
        self.monitor_id
    }

    /// Return a finished frame's pixel buffer for reuse.
    pub fn recycle(&mut self, buffer: Vec<u8>) {
        if let Some(d) = &mut self.dxgi {
            d.recycle(buffer);
        }
    }

    /// Use GDI until DXGI is tried again. The monitor may have changed size or position since the
    /// GDI capturer was created, so look it up again.
    fn fall_back_to_gdi(&mut self, retry_after: Duration) {
        self.using_gdi = true;
        self.next_dxgi_retry = Instant::now() + retry_after;
        if let Some(g) = &mut self.gdi {
            let _ = g.set_monitor(self.monitor_id);
        }
    }

    pub fn set_monitor(&mut self, monitor_id: u8) {
        if monitor_id == self.monitor_id {
            return;
        }
        self.monitor_id = monitor_id;
        self.dxgi = DxgiDesktopCapturer::for_monitor(monitor_id).ok();
        self.dxgi_got_frame = false;
        self.dxgi_start = Instant::now();
        self.using_gdi = self.dxgi.is_none();
        if let Some(ref mut g) = self.gdi {
            let _ = g.set_monitor(monitor_id);
        } else {
            self.gdi = GdiDesktopCapturer::new(monitor_id).ok();
        }
    }

    /// Like [`Self::acquire_frame`], always in main memory.
    pub fn acquire_bgra_frame(&mut self, timeout_ms: u32, max_width: u32, max_height: u32) -> Option<CapturedBgraFrame> {
        match self.acquire_frame(timeout_ms, max_width, max_height, false)? {
            DesktopFrame::Cpu(f) => Some(f),
            DesktopFrame::Gpu(_) => None,
        }
    }

    /// Capture the next desktop frame, automatically falling back to GDI if DXGI errors or
    /// stalls for >400 ms without delivering an initial frame. With `gpu`, DXGI frames stay in video
    /// memory if possible.
    pub fn acquire_frame(
        &mut self,
        timeout_ms: u32,
        max_width: u32,
        max_height: u32,
        gpu: bool,
    ) -> Option<DesktopFrame> {
        if self.using_gdi && Instant::now() >= self.next_dxgi_retry {
            self.next_dxgi_retry = Instant::now() + Duration::from_secs(2);
            if let Ok(cap) = DxgiDesktopCapturer::for_monitor(self.monitor_id) {
                self.dxgi = Some(cap);
                self.dxgi_got_frame = false;
                self.dxgi_start = Instant::now();
                self.using_gdi = false;
            }
        }

        if !self.using_gdi {
            if let Some(ref mut dxgi) = self.dxgi {
                match dxgi.acquire_frame(timeout_ms, max_width, max_height, gpu) {
                    Ok(Some(frame)) => {
                        self.dxgi_got_frame = true;
                        return Some(frame);
                    }
                    Ok(None) => {
                        if !self.dxgi_got_frame
                            && self.dxgi_start.elapsed() > Duration::from_millis(400)
                        {
                            self.fall_back_to_gdi(Duration::from_secs(10));
                        } else {
                            return None;
                        }
                    }
                    Err(_) => {
                        // Usually a resolution change or the UAC desktop, both brief.
                        self.fall_back_to_gdi(Duration::from_secs(1));
                    }
                }
            } else {
                self.using_gdi = true;
            }
        }

        // GDI copies the whole screen on the CPU whether it changed or not, so limit it to 30 fps.
        let wait = self.next_gdi_frame.saturating_duration_since(Instant::now());
        if !wait.is_zero() {
            std::thread::sleep(wait.min(Duration::from_millis(u64::from(timeout_ms))));
            return None;
        }
        self.next_gdi_frame = Instant::now() + Duration::from_millis(33);

        if self.gdi.is_none() {
            self.gdi = GdiDesktopCapturer::new(self.monitor_id).ok();
        }
        self.gdi
            .as_mut()
            .and_then(|g| g.capture_bgra_frame(max_width, max_height).ok())
            .map(DesktopFrame::Cpu)
    }
}
