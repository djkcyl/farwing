//! Click-through layered desktop surfaces. All handles belong to the drawing thread.
//!
//! Each screen keeps what is settled (every stroke but the one being drawn,
//! and the board) in its own buffer; the window shows that plus the stroke
//! being drawn, which is drawn again whole but only inside its bounds, so a
//! point costs that stroke, not the whole drawing.
use crate::{media::capture::Screen, protocol::annotation::Stroke};
use anyhow::{Result, ensure};
use farwing_client_core::features::host::annotation::{Bitmap, Model};
use std::sync::Arc;
use std::{collections::BTreeMap, ptr::null_mut};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::{Gdi::*, GdiPlus::*},
        System::LibraryLoader::GetModuleHandleW,
        UI::{HiDpi::*, WindowsAndMessaging::*},
    },
    core::{BOOL, w},
};

mod brand;

thread_local! {
    static DISPLAY_REVISION: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn check(status: Status) -> Result<()> {
    ensure!(status == Ok, "批注绘制失败（GDI+ {}）", status.0);
    Result::Ok(())
}
struct Runtime {
    token: usize,
    dpi: DPI_AWARENESS_CONTEXT,
}
impl Runtime {
    fn new() -> Result<Self> {
        let mut token = 0;
        let input = GdiplusStartupInput {
            GdiplusVersion: 1,
            ..Default::default()
        };
        unsafe {
            check(GdiplusStartup(&mut token, &input, null_mut()))?;
        }
        let dpi =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        Result::Ok(Self { token, dpi })
    }
}
impl Drop for Runtime {
    fn drop(&mut self) {
        unsafe {
            GdiplusShutdown(self.token);
            if !self.dpi.0.is_null() {
                SetThreadDpiAwarenessContext(self.dpi);
            }
        }
    }
}

pub(crate) struct Overlay {
    layers: BTreeMap<i32, Layer>,
    sources: Vec<Screen>,
    live: Vec<Screen>,
    display_revision: u64,
    foreground: HWND,
    _runtime: Runtime,
}
impl Overlay {
    pub fn new() -> Result<Self> {
        let runtime = Runtime::new()?;
        let ui_access = unsafe {
            use windows::Win32::{Security::*, System::Threading::*};
            let mut token = HANDLE::default();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_ok() {
                let mut value = 0u32;
                let mut length = 0;
                let result = GetTokenInformation(
                    token,
                    TokenUIAccess,
                    Some((&mut value as *mut u32).cast()),
                    4,
                    &mut length,
                );
                let _ = CloseHandle(token);
                result.ok().map(|_| value != 0)
            } else {
                None
            }
        };
        tracing::info!(
            ?ui_access,
            "host annotation overlay initialized on interactive desktop"
        );
        static CLASS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        ensure!(
            *CLASS.get_or_init(|| unsafe {
                let class = WNDCLASSW {
                    lpfnWndProc: Some(window_proc),
                    hInstance: GetModuleHandleW(None).unwrap_or_default().into(),
                    lpszClassName: w!("Farwing.Annotation.Overlay"),
                    ..Default::default()
                };
                RegisterClassW(&class) != 0
            }),
            "无法注册批注窗口"
        );
        Result::Ok(Self {
            layers: BTreeMap::new(),
            sources: Vec::new(),
            live: Vec::new(),
            display_revision: DISPLAY_REVISION.get(),
            foreground: HWND::default(),
            _runtime: runtime,
        })
    }
    pub fn pump(&self) {
        unsafe {
            let mut message = MSG::default();
            for _ in 0..64 {
                if !PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                    break;
                }
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
    }
    pub fn hide(&self) {
        for layer in self.layers.values() {
            unsafe {
                let _ = ShowWindow(layer.hwnd, SW_HIDE);
            }
        }
    }
    pub fn needs_refresh(&self) -> bool {
        self.display_revision != DISPLAY_REVISION.get()
    }
    pub fn maintain_visibility(&mut self) -> Result<()> {
        let foreground = unsafe { GetForegroundWindow() };
        if foreground != self.foreground {
            self.foreground = foreground;
            for layer in self.layers.values() {
                layer.raise()?;
            }
        }
        Result::Ok(())
    }
    pub fn render(
        &mut self,
        screens: &[Screen],
        model: &Model,
        selected: Option<i32>,
    ) -> Result<()> {
        let Model {
            strokes,
            pictures,
            boards,
            dirty,
            appended,
            ..
        } = model;
        let has_content = |id| {
            selected == Some(id)
                || boards.contains_key(&id)
                || pictures.keys().any(|(screen, _)| *screen == id)
                || strokes.keys().any(|(screen, _)| *screen == id)
        };
        // Display notifications are independent of the media inventory timer.
        // Bind by source name AND monitor identity, never nearest-monitor fallback.
        let refresh = self.sources != screens || self.needs_refresh();
        if refresh {
            self.live = live_screens(screens)?;
            self.sources = screens.to_vec();
            self.display_revision = DISPLAY_REVISION.get();
        }
        let screens = &self.live;
        self.layers.retain(|id, layer| {
            screens.iter().any(|s| s.id == *id && layer.matches(s)) && has_content(*id)
        });
        let total: u64 = screens
            .iter()
            .filter(|s| has_content(s.id))
            .map(|s| u64::from(s.width) * u64::from(s.height))
            .sum();
        ensure!(total <= 64 * 1024 * 1024, "批注覆盖面积超限");
        for screen in screens {
            if !has_content(screen.id) {
                continue;
            }
            let on_screen = || {
                strokes
                    .range((screen.id, 0)..=(screen.id, u32::MAX))
                    .map(|(_, s)| s.as_ref())
            };
            let board = boards.get(&screen.id).copied();
            let fresh = !self.layers.contains_key(&screen.id);
            if fresh {
                self.layers.insert(screen.id, Layer::new(screen)?);
            }
            let layer = self.layers.get_mut(&screen.id).unwrap();
            if fresh || dirty.contains(&screen.id) || refresh {
                layer.pictures = pictures
                    .range((screen.id, 0)..=(screen.id, u32::MAX))
                    .map(|(_, bitmap)| Arc::clone(bitmap))
                    .collect();
                layer.draw(board, on_screen())?;
                continue;
            }
            for key in appended.range((screen.id, 0)..=(screen.id, u32::MAX)) {
                if let Some(stroke) = strokes.get(key) {
                    layer.extend(board, stroke, on_screen)?;
                }
            }
        }
        Result::Ok(())
    }
}
unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_DISPLAYCHANGE | WM_DPICHANGED => {
            DISPLAY_REVISION.set(DISPLAY_REVISION.get().wrapping_add(1));
            LRESULT(0)
        }
        WM_PAINT => {
            let mut paint = PAINTSTRUCT::default();
            unsafe {
                BeginPaint(hwnd, &mut paint);
                let _ = EndPaint(hwnd, &paint);
            }
            LRESULT(0)
        }
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_ERASEBKGND => LRESULT(1),
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}
struct Layer {
    hwnd: HWND,
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    /// What the window shows.
    pixels: *mut u32,
    image: *mut GpBitmap,
    graphics: *mut GpGraphics,
    /// The settled strokes and the board.
    settled: Vec<u32>,
    pictures: Vec<Arc<Bitmap>>,
    settled_image: *mut GpBitmap,
    settled_graphics: *mut GpGraphics,
    /// The strokes in `settled`, and the one drawn over it with its bounds.
    baked: std::collections::BTreeSet<u32>,
    live: Option<(u32, RECT)>,
    screen: Screen,
    brand: Option<brand::Brand>,
}
impl Layer {
    fn raise(&self) -> Result<()> {
        unsafe {
            SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            )?;
        }
        Result::Ok(())
    }
    fn matches(&self, s: &Screen) -> bool {
        self.screen.device_name == s.device_name
            && self.screen.identity == s.identity
            && self.screen.adapter == s.adapter
            && self.screen.width == s.width
            && self.screen.height == s.height
            && self.screen.left == s.left
            && self.screen.top == s.top
            && self.screen.dpi_scale == s.dpi_scale
    }
    fn new(screen: &Screen) -> Result<Self> {
        ensure!(
            screen.width > 0
                && screen.height > 0
                && screen.width <= 16384
                && screen.height <= 16384
                && u64::from(screen.width) * u64::from(screen.height) <= 32 * 1024 * 1024,
            "批注显示器尺寸无效"
        );
        let mut layer = Self {
            hwnd: HWND::default(),
            dc: HDC::default(),
            bitmap: HBITMAP::default(),
            old: HGDIOBJ::default(),
            pixels: null_mut(),
            image: null_mut(),
            graphics: null_mut(),
            settled: vec![0; screen.width as usize * screen.height as usize],
            settled_image: null_mut(),
            pictures: Vec::new(),
            settled_graphics: null_mut(),
            baked: std::collections::BTreeSet::new(),
            live: None,
            screen: screen.clone(),
            brand: None,
        };
        unsafe {
            layer.hwnd = CreateWindowExW(
                WS_EX_LAYERED
                    | WS_EX_TRANSPARENT
                    | WS_EX_NOACTIVATE
                    | WS_EX_TOOLWINDOW
                    | WS_EX_TOPMOST,
                w!("Farwing.Annotation.Overlay"),
                w!("Farwing 批注"),
                WS_POPUP,
                screen.left,
                screen.top,
                screen.width as i32,
                screen.height as i32,
                None,
                None,
                Some(GetModuleHandleW(None)?.into()),
                None,
            )?;
            layer.dc = CreateCompatibleDC(None);
            ensure!(!layer.dc.0.is_null(), "创建批注DC失败");
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: screen.width as i32,
                    biHeight: -(screen.height as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut pixels = null_mut();
            layer.bitmap =
                CreateDIBSection(Some(layer.dc), &info, DIB_RGB_COLORS, &mut pixels, None, 0)?;
            ensure!(!pixels.is_null(), "创建批注像素失败");
            layer.pixels = pixels.cast();
            layer.old = SelectObject(layer.dc, layer.bitmap.into());
            ensure!(
                !layer.old.0.is_null() && layer.old.0 as isize != -1,
                "选择批注表面失败"
            );
            check(GdipCreateBitmapFromScan0(
                screen.width as i32,
                screen.height as i32,
                screen.width as i32 * 4,
                0x000e200b,
                Some(pixels.cast()),
                &mut layer.image,
            ))?;
            check(GdipGetImageGraphicsContext(
                layer.image.cast(),
                &mut layer.graphics,
            ))?;
            check(GdipCreateBitmapFromScan0(
                screen.width as i32,
                screen.height as i32,
                screen.width as i32 * 4,
                0x000e200b,
                Some(layer.settled.as_mut_ptr().cast()),
                &mut layer.settled_image,
            ))?;
            check(GdipGetImageGraphicsContext(
                layer.settled_image.cast(),
                &mut layer.settled_graphics,
            ))?;
            for graphics in [layer.graphics, layer.settled_graphics] {
                check(GdipSetSmoothingMode(graphics, SmoothingModeAntiAlias))?;
                check(GdipSetPixelOffsetMode(graphics, PixelOffsetModeHalf))?;
                check(GdipSetCompositingQuality(graphics, CompositingQualityHighQuality))?;
            }
        }
        Result::Ok(layer)
    }
    fn draw_brand(&mut self, color: u32, scale: f32) -> Result<()> {
        if self.brand.is_none() {
            self.brand = Some(brand::Brand::new(&self.screen, scale)?);
        }
        self.brand
            .as_ref()
            .unwrap()
            .draw(self.settled_graphics, color, self.screen.width)
    }
    /// Everything again: the board and every stroke settle; the window
    /// shows them.
    fn draw<'a>(
        &mut self,
        board: Option<u32>,
        strokes: impl Iterator<Item = &'a Stroke>,
    ) -> Result<()> {
        self.settle(board, strokes, None)?;
        self.live = None;
        self.copy(self.whole(), false);
        self.present(None)?;
        self.raise()
    }

    /// Draws the board and `strokes` (but `except`) into the settled buffer.
    fn settle<'a>(
        &mut self,
        board: Option<u32>,
        strokes: impl Iterator<Item = &'a Stroke>,
        except: Option<u32>,
    ) -> Result<()> {
        let g = self.settled_graphics;
        unsafe {
            check(GdipSetCompositingMode(g, CompositingModeSourceCopy))?;
            check(GdipGraphicsClear(g, board.unwrap_or(0)))?;
            check(GdipSetCompositingMode(g, CompositingModeSourceOver))?;
        }
        let scale = self.scale();
        if let Some(color) = board {
            self.draw_brand(color, scale)?;
        }
        for picture in &self.pictures {
            draw_picture(
                g,
                picture,
                self.screen.width as f32,
                self.screen.height as f32,
            )?;
        }
        self.baked.clear();
        for stroke in strokes.filter(|s| Some(s.id) != except) {
            draw_stroke(g, stroke, self.screen.width as f32, self.screen.height as f32, scale)?;
            self.baked.insert(stroke.id);
        }
        unsafe { check(GdipFlush(g, FlushIntentionSync)) }
    }

    /// `stroke` grew: the stroke drawn before it settles, and it is drawn
    /// again over the settled buffer inside its bounds.
    fn extend<'a, I: Iterator<Item = &'a Stroke>>(
        &mut self,
        board: Option<u32>,
        stroke: &Stroke,
        all: impl Fn() -> I,
    ) -> Result<()> {
        let mut bounds = self.bounds(stroke);
        match self.live {
            Some((id, drawn)) if id == stroke.id => bounds = union(bounds, drawn),
            Some((id, drawn)) => {
                // The window holds it exactly as drawn.
                self.copy(drawn, true);
                self.baked.insert(id);
                self.live = None;
            }
            None => {}
        }
        if self.baked.contains(&stroke.id) {
            // A stroke that settled grows again: settle the rest without it.
            self.settle(board, all(), Some(stroke.id))?;
            self.copy(self.whole(), false);
            bounds = self.whole();
        }
        self.copy(bounds, false);
        let scale = self.scale();
        unsafe {
            check(GdipSetClipRectI(
                self.graphics,
                bounds.left,
                bounds.top,
                bounds.right - bounds.left,
                bounds.bottom - bounds.top,
                CombineModeReplace,
            ))?;
            let drawn = draw_stroke(self.graphics, stroke, self.screen.width as f32, self.screen.height as f32, scale);
            check(GdipResetClip(self.graphics))?;
            drawn?;
            check(GdipFlush(self.graphics, FlushIntentionSync))?;
        }
        self.live = Some((stroke.id, bounds));
        self.present(Some(bounds))
    }

    fn scale(&self) -> f32 {
        unsafe { GetDpiForWindow(self.hwnd) }.max(96) as f32 / 96.0
    }

    fn whole(&self) -> RECT {
        RECT {
            left: 0,
            top: 0,
            right: self.screen.width as i32,
            bottom: self.screen.height as i32,
        }
    }

    /// Where `stroke` can paint, clipped to the screen.
    fn bounds(&self, stroke: &Stroke) -> RECT {
        let (w, h) = (self.screen.width as f32, self.screen.height as f32);
        let margin = (stroke.width * self.scale()).max(1.0) / 2.0 + 3.0;
        let (mut left, mut top, mut right, mut bottom) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for p in &stroke.points {
            left = left.min(p.x * w);
            right = right.max(p.x * w);
            top = top.min(p.y * h);
            bottom = bottom.max(p.y * h);
        }
        if stroke.points.is_empty() {
            return RECT::default();
        }
        let whole = self.whole();
        RECT {
            left: ((left - margin).floor() as i32).clamp(0, whole.right),
            top: ((top - margin).floor() as i32).clamp(0, whole.bottom),
            right: ((right + margin).ceil() as i32).clamp(0, whole.right),
            bottom: ((bottom + margin).ceil() as i32).clamp(0, whole.bottom),
        }
    }

    /// Copies `area` from the settled buffer to the window's (or back).
    fn copy(&mut self, area: RECT, to_settled: bool) {
        let width = self.screen.width as usize;
        let (left, right) = (area.left.max(0) as usize, area.right.max(0) as usize);
        if right <= left {
            return;
        }
        let len = self.settled.len();
        // SAFETY: the DIB section holds width x height 32-bit pixels and
        // lives as long as the layer; the two buffers do not overlap.
        let shown = unsafe { std::slice::from_raw_parts_mut(self.pixels, len) };
        for y in area.top.max(0) as usize..area.bottom.max(0) as usize {
            let row = y * width;
            if to_settled {
                self.settled[row + left..row + right].copy_from_slice(&shown[row + left..row + right]);
            } else {
                shown[row + left..row + right].copy_from_slice(&self.settled[row + left..row + right]);
            }
        }
    }

    /// Shows the window's buffer; only `dirty` changed when given.
    fn present(&self, dirty: Option<RECT>) -> Result<()> {
        let destination = POINT {
            x: self.screen.left,
            y: self.screen.top,
        };
        let size = SIZE {
            cx: self.screen.width as i32,
            cy: self.screen.height as i32,
        };
        let source = POINT::default();
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let dirty = dirty.filter(|r| r.right > r.left && r.bottom > r.top);
        let info = UPDATELAYEREDWINDOWINFO {
            cbSize: std::mem::size_of::<UPDATELAYEREDWINDOWINFO>() as u32,
            hdcDst: HDC::default(),
            pptDst: &destination,
            psize: &size,
            hdcSrc: self.dc,
            pptSrc: &source,
            crKey: COLORREF(0),
            pblend: &blend,
            dwFlags: ULW_ALPHA,
            prcDirty: dirty.as_ref().map_or(std::ptr::null(), |r| r as *const RECT),
        };
        unsafe { UpdateLayeredWindowIndirect(self.hwnd, &info).ok()? };
        Result::Ok(())
    }
}

fn union(a: RECT, b: RECT) -> RECT {
    RECT {
        left: a.left.min(b.left),
        top: a.top.min(b.top),
        right: a.right.max(b.right),
        bottom: a.bottom.max(b.bottom),
    }
}

fn live_screens(screens: &[Screen]) -> Result<Vec<Screen>> {
    unsafe extern "system" fn collect(
        monitor: HMONITOR,
        _: HDC,
        _: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        let monitors = unsafe { &mut *(data.0 as *mut Vec<(String, RECT, Option<u32>)>) };
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if unsafe { GetMonitorInfoW(monitor, &mut info.monitorInfo) }.as_bool() {
            let n = info
                .szDevice
                .iter()
                .position(|v| *v == 0)
                .unwrap_or(info.szDevice.len());
            let (mut x, mut y) = (0, 0);
            let dpi = unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y) }
                .ok()
                .filter(|_| x > 0)
                .map(|_| (x * 100 + 48) / 96);
            monitors.push((
                String::from_utf16_lossy(&info.szDevice[..n]),
                info.monitorInfo.rcMonitor,
                dpi,
            ));
        }
        BOOL(1)
    }
    let mut monitors = Vec::<(String, RECT, Option<u32>)>::new();
    unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM((&mut monitors as *mut Vec<(String, RECT, Option<u32>)>) as isize),
        )
    }
    .ok()?;
    let mut live = Vec::new();
    for source in screens {
        let Some((_, rect, dpi)) = monitors
            .iter()
            .find(|(name, _, _)| name.eq_ignore_ascii_case(&source.device_name))
        else {
            continue;
        };
        if let Some(identity) = &source.identity
            && !super::capture::display_matches(&source.device_name, identity)
        {
            continue;
        }
        let mut screen = source.clone();
        screen.left = rect.left;
        screen.top = rect.top;
        screen.width = u32::try_from(rect.right - rect.left)?;
        screen.height = u32::try_from(rect.bottom - rect.top)?;
        screen.dpi_scale = dpi.or(screen.dpi_scale);
        live.push(screen);
    }
    Result::Ok(live)
}
impl Drop for Layer {
    fn drop(&mut self) {
        unsafe {
            if !self.settled_graphics.is_null() {
                GdipDeleteGraphics(self.settled_graphics);
            }
            if !self.settled_image.is_null() {
                GdipDisposeImage(self.settled_image.cast());
            }
            if !self.graphics.is_null() {
                GdipDeleteGraphics(self.graphics);
            }
            if !self.image.is_null() {
                GdipDisposeImage(self.image.cast());
            }
            if !self.old.0.is_null() && self.old.0 as isize != -1 {
                SelectObject(self.dc, self.old);
            }
            if !self.bitmap.0.is_null() {
                let _ = DeleteObject(self.bitmap.into());
            }
            if !self.dc.0.is_null() {
                let _ = DeleteDC(self.dc);
            }
            if !self.hwnd.0.is_null() {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}
struct StrokeObjects {
    pen: *mut GpPen,
    brush: *mut GpSolidFill,
    path: *mut GpPath,
}
impl Drop for StrokeObjects {
    fn drop(&mut self) {
        unsafe {
            if !self.path.is_null() {
                GdipDeletePath(self.path);
            }
            if !self.brush.is_null() {
                GdipDeleteBrush(self.brush.cast());
            }
            if !self.pen.is_null() {
                GdipDeletePen(self.pen);
            }
        }
    }
}
fn draw_picture(g: *mut GpGraphics, picture: &Bitmap, width: f32, height: f32) -> Result<()> {
    let [left, top, right, bottom] = picture.bounds;
    let mut bitmap = null_mut();
    // The pixel buffer outlives the bitmap. Dispose the native view even
    // if drawing fails; the model retains the source for later redraws.
    unsafe {
        check(GdipCreateBitmapFromScan0(
            picture.width as i32,
            picture.height as i32,
            picture.width as i32 * 4,
            0x000e200b,
            Some(picture.pixels.as_ptr()),
            &mut bitmap,
        ))?;
        let result = GdipDrawImageRect(
            g,
            bitmap.cast(),
            left * width,
            top * height,
            (right - left) * width,
            (bottom - top) * height,
        );
        GdipDisposeImage(bitmap.cast());
        check(result)
    }
}

fn draw_stroke(
    g: *mut GpGraphics,
    stroke: &Stroke,
    width: f32,
    height: f32,
    scale: f32,
) -> Result<()> {
    let points: Vec<_> = stroke
        .points
        .iter()
        .map(|p| [p.x * width, p.y * height])
        .collect();
    let Some(&first) = points.first() else {
        return Result::Ok(());
    };
    let line = (stroke.width * scale).max(1.0);
    let color = stroke.color;
    let mut objects = StrokeObjects {
        pen: null_mut(),
        brush: null_mut(),
        path: null_mut(),
    };
    unsafe {
        check(GdipCreatePen1(color, line, UnitPixel, &mut objects.pen))?;
        check(GdipSetPenLineJoin(objects.pen, LineJoinRound))?;
        check(GdipSetPenStartCap(objects.pen, LineCapRound))?;
        check(GdipSetPenEndCap(objects.pen, LineCapRound))?;
        check(GdipCreateSolidFill(color, &mut objects.brush))?;
        if points.len() == 1 {
            check(GdipFillEllipse(
                g,
                objects.brush.cast(),
                first[0] - line / 2.0,
                first[1] - line / 2.0,
                line,
                line,
            ))?;
        } else {
            check(GdipCreatePath(FillModeAlternate, &mut objects.path))?;
            let mut start = first;
            // Midpoint quadratic smoothing, expressed as cubic Beziers. The
            // last segment reaches the actual endpoint; batches don't add caps.
            for i in 1..points.len() {
                let control = points[i - 1];
                let end = if i == points.len() - 1 {
                    points[i]
                } else {
                    [
                        (control[0] + points[i][0]) * 0.5,
                        (control[1] + points[i][1]) * 0.5,
                    ]
                };
                let c1 = [
                    start[0] + (control[0] - start[0]) * 2.0 / 3.0,
                    start[1] + (control[1] - start[1]) * 2.0 / 3.0,
                ];
                let c2 = [
                    end[0] + (control[0] - end[0]) * 2.0 / 3.0,
                    end[1] + (control[1] - end[1]) * 2.0 / 3.0,
                ];
                check(GdipAddPathBezier(
                    objects.path,
                    start[0],
                    start[1],
                    c1[0],
                    c1[1],
                    c2[0],
                    c2[1],
                    end[0],
                    end[1],
                ))?;
                start = end;
            }
            check(GdipDrawPath(g, objects.pen, objects.path))?;
        }
    }
    Result::Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::annotation::Point;

    /// A zigzag scribble, `n` points, the `index`-th across the screen.
    fn scribble(index: u32, n: usize) -> Stroke {
        let row = (index % 30) as f32 / 30.0;
        let column = (index / 30) as f32 / 10.0;
        Stroke {
            id: index + 1,
            screen: 1,
            points: (0..n)
                .map(|i| Point {
                    x: column + i as f32 / n as f32 * 0.09,
                    y: row + if i % 2 == 0 { 0.0 } else { 0.03 },
                })
                .collect(),
            width: 4.0,
            color: 0xc0ff_2020,
        }
    }

    /// Off the desktop, so nothing shows: a drawing of 300 strokes grows
    /// ten points at a time; a point should cost the stroke, not the scene.
    #[test]
    fn a_growing_drawing_costs_its_stroke() {
        let _overlay = Overlay::new().unwrap();
        let screen = Screen {
            id: 1,
            device_name: String::new(),
            display_name: String::new(),
            width: 2560,
            height: 1440,
            left: -40_000,
            top: -40_000,
            primary: false,
            fps: 60,
            dpi_scale: None,
            hdr: false,
            adapter: 0,
            render_adapter: None,
            identity: None,
        };
        let mut layer = Layer::new(&screen).unwrap();
        layer.draw(None, std::iter::empty()).unwrap();
        let mut done: Vec<Stroke> = Vec::new();
        let mut per_batch = Vec::new();
        for index in 0..300 {
            let full = scribble(index, 120);
            let started = std::time::Instant::now();
            for end in (10..=full.points.len()).step_by(10) {
                let mut growing = full.clone();
                growing.points.truncate(end);
                let all = done.clone();
                layer.extend(None, &growing, || all.iter()).unwrap();
            }
            per_batch.push(started.elapsed().as_secs_f64() * 1000.0 / 12.0);
            done.push(full);
        }
        let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len() as f64;
        let (first, last) = (mean(&per_batch[..20]), mean(&per_batch[280..]));
        // The whole scene, as before: the cost of one update then.
        let started = std::time::Instant::now();
        layer.draw(None, done.iter()).unwrap();
        let full = started.elapsed().as_secs_f64() * 1000.0;
        println!("per update: first strokes {first:.2} ms, last strokes {last:.2} ms; whole scene {full:.1} ms");
        assert!(last < first * 3.0 + 1.0, "{last:.2} ms against {first:.2} ms");
    }
}
