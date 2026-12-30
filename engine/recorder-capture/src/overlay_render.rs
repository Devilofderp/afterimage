use crate::keyboard_overlay::{
    KEY_BIT_A, KEY_BIT_CTRL, KEY_BIT_D, KEY_BIT_E, KEY_BIT_F, KEY_BIT_LMB, KEY_BIT_M4, KEY_BIT_M5,
    KEY_BIT_MMB, KEY_BIT_Q, KEY_BIT_R, KEY_BIT_RMB, KEY_BIT_S, KEY_BIT_SCROLL_DOWN,
    KEY_BIT_SCROLL_UP, KEY_BIT_SHIFT, KEY_BIT_SPACE, KEY_BIT_TAB, KEY_BIT_W,
};
use anyhow::{anyhow, Context, Result};
use parking_lot::{Condvar, Mutex};
use recorder_core::{KeyboardOverlayConfig, KeyboardOverlayStyle};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_BEZIER_SEGMENT, D2D1_COLOR_F, D2D1_FIGURE_BEGIN_FILLED,
    D2D1_FIGURE_BEGIN_HOLLOW, D2D1_FIGURE_END_CLOSED, D2D1_FIGURE_END_OPEN, D2D1_GRADIENT_STOP,
    D2D1_PIXEL_FORMAT, D2D_RECT_F,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1Bitmap, ID2D1DCRenderTarget, ID2D1Factory, ID2D1Geometry,
    ID2D1LinearGradientBrush, ID2D1RenderTarget, ID2D1SolidColorBrush, ID2D1StrokeStyle,
    D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR, D2D1_CAP_STYLE_ROUND,
    D2D1_COMPATIBLE_RENDER_TARGET_OPTIONS_NONE, D2D1_DRAW_TEXT_OPTIONS_NONE,
    D2D1_EXTEND_MODE_CLAMP, D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_GAMMA_2_2,
    D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES, D2D1_LINE_JOIN_ROUND, D2D1_RENDER_TARGET_PROPERTIES,
    D2D1_RENDER_TARGET_TYPE_SOFTWARE, D2D1_ROUNDED_RECT, D2D1_STROKE_STYLE_PROPERTIES,
    D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
};
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat, DWRITE_FACTORY_TYPE_SHARED,
    DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD,
    DWRITE_MEASURING_MODE_NATURAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_WORD_WRAPPING_NO_WRAP,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GdiFlush, SelectObject,
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ,
};
use windows_core::{w, Interface};
use windows_numerics::{Matrix3x2, Vector2};

const MOUSE_W: f32 = 96.0;
const MOUSE_H: f32 = 144.0;

// The style cards in SettingsView.xaml use the same path data.
const MOUSE_BODY: &str = "M 48,0 C 72,0 88,6 91,30 C 93,48 87,62 89,80 C 91,98 93.5,102 92,114 C 88.5,134 70,144 48,144 C 26,144 7.5,134 4,114 C 2.5,102 5,98 7,80 C 9,62 3,48 5,30 C 8,6 24,0 48,0 Z";
const MOUSE_LEFT: &str = "M 46.2,3.4 C 25,4 11.5,9.5 8.6,31 C 7,46 11.4,54 11.2,64 C 21,69.6 34,72.4 46.2,72.8 L 46.2,68.6 C 39.4,67.8 34.4,62.6 34.4,55.8 L 34.4,25.4 C 34.4,18.6 39.4,13.4 46.2,12.6 Z";
const MOUSE_RIGHT: &str = "M 49.8,3.4 C 71,4 84.5,9.5 87.4,31 C 89,46 84.6,54 84.8,64 C 75,69.6 62,72.4 49.8,72.8 L 49.8,68.6 C 56.6,67.8 61.6,62.6 61.6,55.8 L 61.6,25.4 C 61.6,18.6 56.6,13.4 49.8,12.6 Z";
const MOUSE_PALM: &str = "M 11,68.2 C 22,74.4 35,76.6 48,76.6 C 61,76.6 74,74.4 85,68.2 C 84.6,84 88.6,100 88.4,112 C 85.4,130.6 68.6,140.4 48,140.4 C 27.4,140.4 10.6,130.6 7.6,112 C 7.4,100 11.4,84 11,68.2 Z";
const MOUSE_M5: &str = "M 6.6,59.6 C 0.6,60.4 -3.2,64 -3.6,69.6 L -3.6,78.6 C -3.4,81.2 -2.2,82.4 0.2,82.4 L 7.4,82.4 C 9.8,82.4 10.8,81.2 10.6,78.8 L 9.8,62.4 C 9.6,60.4 8.6,59.3 6.6,59.6 Z";
const MOUSE_M4: &str = "M 0,85.8 C -2.4,85.8 -3.6,87 -3.8,89.6 L -4.4,99.6 C -4.6,105 -1.6,108.6 3.4,109.4 C 5.6,109.8 7,108.8 7.4,106.6 L 9.8,89.4 C 10.2,87 9.2,85.8 6.8,85.8 Z";
const SCROLL_UP: &str = "M 43.6,23.6 L 48,19 L 52.4,23.6";
const SCROLL_DOWN: &str = "M 43.6,57.6 L 48,62.2 L 52.4,57.6";
const COMPACT_SCROLL_UP: &str = "M 0,7 L 6,1 L 12,7";
const COMPACT_SCROLL_DOWN: &str = "M 0,1 L 6,7 L 12,1";

const COMPACT_MOUSE_SCALE: f32 = 0.38;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OverlayFrameKey {
    pub style: KeyboardOverlayStyle,
    pub mask: u64,
    pub opacity_pct: u32,
    pub scale_pct: u32,
}

impl OverlayFrameKey {
    pub fn new(cfg: &KeyboardOverlayConfig, mask: u64) -> Self {
        Self {
            style: cfg.style,
            mask: mask & visible_key_bits(cfg.style),
            opacity_pct: (cfg.opacity.clamp(0.25, 1.0) * 100.0).round() as u32,
            scale_pct: (cfg.scale.clamp(0.5, 2.0) * 100.0).round() as u32,
        }
    }

    fn scale(&self) -> f32 {
        self.scale_pct as f32 / 100.0
    }

    pub fn pixel_size(&self) -> (u32, u32) {
        let (w, h) = overlay_canvas_dimensions(self.style);
        (
            (w as f32 * self.scale()).ceil() as u32,
            (h as f32 * self.scale()).ceil() as u32,
        )
    }
}

pub fn overlay_canvas_dimensions(style: KeyboardOverlayStyle) -> (u32, u32) {
    match style {
        KeyboardOverlayStyle::CompactKeys => (416, 80),
        KeyboardOverlayStyle::ObsidianCrimson | KeyboardOverlayStyle::MinimalGlass => (430, 176),
    }
}

struct KeyDef {
    label: &'static str,
    bit: u64,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

const fn key(label: &'static str, bit: u64, x: f32, y: f32, w: f32, h: f32) -> KeyDef {
    KeyDef { label, bit, x, y, w, h }
}

const FULL_KEYS: &[KeyDef] = &[
    key("TAB", KEY_BIT_TAB, 14.0, 14.0, 60.0, 44.0),
    key("Q", KEY_BIT_Q, 80.0, 14.0, 46.0, 44.0),
    key("W", KEY_BIT_W, 132.0, 14.0, 46.0, 44.0),
    key("E", KEY_BIT_E, 184.0, 14.0, 46.0, 44.0),
    key("R", KEY_BIT_R, 236.0, 14.0, 46.0, 44.0),
    key("SHIFT", KEY_BIT_SHIFT, 14.0, 64.0, 72.0, 44.0),
    key("A", KEY_BIT_A, 92.0, 64.0, 46.0, 44.0),
    key("S", KEY_BIT_S, 144.0, 64.0, 46.0, 44.0),
    key("D", KEY_BIT_D, 196.0, 64.0, 46.0, 44.0),
    key("F", KEY_BIT_F, 248.0, 64.0, 46.0, 44.0),
    key("CTRL", KEY_BIT_CTRL, 14.0, 114.0, 72.0, 44.0),
    key("SPACE", KEY_BIT_SPACE, 92.0, 114.0, 202.0, 44.0),
];

const COMPACT_KEYS: &[KeyDef] = &[
    key("W", KEY_BIT_W, 14.0, 21.0, 38.0, 36.0),
    key("A", KEY_BIT_A, 57.0, 21.0, 38.0, 36.0),
    key("S", KEY_BIT_S, 100.0, 21.0, 38.0, 36.0),
    key("D", KEY_BIT_D, 143.0, 21.0, 38.0, 36.0),
    key("SHIFT", KEY_BIT_SHIFT, 186.0, 21.0, 60.0, 36.0),
    key("SPACE", KEY_BIT_SPACE, 251.0, 21.0, 72.0, 36.0),
];

const MOUSE_BITS: u64 = KEY_BIT_LMB
    | KEY_BIT_RMB
    | KEY_BIT_MMB
    | KEY_BIT_M4
    | KEY_BIT_M5
    | KEY_BIT_SCROLL_UP
    | KEY_BIT_SCROLL_DOWN;

fn style_keys(style: KeyboardOverlayStyle) -> &'static [KeyDef] {
    match style {
        KeyboardOverlayStyle::CompactKeys => COMPACT_KEYS,
        _ => FULL_KEYS,
    }
}

fn visible_key_bits(style: KeyboardOverlayStyle) -> u64 {
    style_keys(style).iter().fold(MOUSE_BITS, |m, k| m | k.bit)
}

type Rgba = (u32, f32);

struct FaceColors {
    face: [Rgba; 2],
    border: [Rgba; 2],
    ink: Rgba,
}

struct Palette {
    idle: FaceColors,
    active: FaceColors,
    body: [Rgba; 2],
    slot: Rgba,
    skirt: Rgba,
    active_skirt: Rgba,
    glow: Rgba,
    text_shadow: Rgba,
    radius: f32,
    depth: f32,
}

fn palette(style: KeyboardOverlayStyle) -> Palette {
    match style {
        KeyboardOverlayStyle::ObsidianCrimson => Palette {
            idle: FaceColors {
                face: [(0x2A2F3C, 0.95), (0x181B24, 0.95)],
                border: [(0x59627A, 0.95), (0x2C3242, 0.95)],
                ink: (0xEDF0F6, 1.0),
            },
            active: FaceColors {
                face: [(0xF5384A, 1.0), (0xC2121F, 1.0)],
                border: [(0xFF9AA2, 1.0), (0xE8283A, 1.0)],
                ink: (0xFFFFFF, 1.0),
            },
            body: [(0x14161D, 0.95), (0x0C0E13, 0.95)],
            slot: (0x08090C, 1.0),
            skirt: (0x090A0E, 0.92),
            active_skirt: (0x6E0A13, 1.0),
            glow: (0xFF2236, 1.0),
            text_shadow: (0x000000, 0.35),
            radius: 9.0,
            depth: 3.0,
        },
        KeyboardOverlayStyle::MinimalGlass => Palette {
            idle: FaceColors {
                face: [(0xC9DDF2, 0.30), (0x24344C, 0.42)],
                border: [(0xFFFFFF, 0.72), (0xD6E6F8, 0.30)],
                ink: (0xFFFFFF, 1.0),
            },
            active: FaceColors {
                face: [(0x8EDCFF, 1.0), (0x2FB2F2, 1.0)],
                border: [(0xFFFFFF, 1.0), (0xBDEBFF, 1.0)],
                ink: (0x06202F, 1.0),
            },
            body: [(0x1A2636, 0.26), (0x101A28, 0.34)],
            slot: (0x0B1420, 0.55),
            skirt: (0x000000, 0.0),
            active_skirt: (0x000000, 0.0),
            glow: (0x4CC6FF, 1.0),
            text_shadow: (0x05101C, 0.55),
            radius: 12.0,
            depth: 0.0,
        },
        KeyboardOverlayStyle::CompactKeys => Palette {
            idle: FaceColors {
                face: [(0x282D3B, 0.94), (0x1B1F2A, 0.94)],
                border: [(0x515A72, 0.90), (0x323949, 0.90)],
                ink: (0xDDE2EC, 1.0),
            },
            active: FaceColors {
                face: [(0xFA4B55, 1.0), (0xD81E2B, 1.0)],
                border: [(0xFFB0B4, 1.0), (0xF04450, 1.0)],
                ink: (0xFFFFFF, 1.0),
            },
            body: [(0x14161D, 0.95), (0x0C0E13, 0.95)],
            slot: (0x08090C, 1.0),
            skirt: (0x000000, 0.0),
            active_skirt: (0x000000, 0.0),
            glow: (0xFF3343, 1.0),
            text_shadow: (0x000000, 0.30),
            radius: 18.0,
            depth: 0.0,
        },
    }
}

fn color(c: Rgba) -> D2D1_COLOR_F {
    let ch = |shift: u32| ((c.0 >> shift) & 0xFF) as f32 / 255.0;
    D2D1_COLOR_F {
        r: ch(16),
        g: ch(8),
        b: ch(0),
        a: c.1,
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum PathCmd {
    Move([f32; 2]),
    Line([f32; 2]),
    Cubic([f32; 6]),
    Close,
}

fn parse_path(data: &str) -> Result<Vec<PathCmd>> {
    let mut tokens = data
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|t| !t.is_empty());
    let mut out = Vec::new();
    while let Some(cmd) = tokens.next() {
        let mut num = || -> Result<f32> {
            let t = tokens
                .next()
                .ok_or_else(|| anyhow!("Path data ended inside '{}'", cmd))?;
            t.parse().with_context(|| format!("Bad path number '{}'", t))
        };
        out.push(match cmd {
            "M" => PathCmd::Move([num()?, num()?]),
            "L" => PathCmd::Line([num()?, num()?]),
            "C" => PathCmd::Cubic([num()?, num()?, num()?, num()?, num()?, num()?]),
            "Z" => PathCmd::Close,
            other => return Err(anyhow!("Unsupported path command '{}'", other)),
        });
    }
    Ok(out)
}

fn vec2(x: f32, y: f32) -> Vector2 {
    Vector2 { X: x, Y: y }
}

fn build_path(factory: &ID2D1Factory, data: &str) -> Result<ID2D1Geometry> {
    let cmds = parse_path(data)?;
    let closed = cmds.last() == Some(&PathCmd::Close);
    unsafe {
        let geom = factory.CreatePathGeometry()?;
        let sink = geom.Open()?;
        for c in &cmds {
            match *c {
                PathCmd::Move([x, y]) => sink.BeginFigure(
                    vec2(x, y),
                    if closed {
                        D2D1_FIGURE_BEGIN_FILLED
                    } else {
                        D2D1_FIGURE_BEGIN_HOLLOW
                    },
                ),
                PathCmd::Line([x, y]) => sink.AddLine(vec2(x, y)),
                PathCmd::Cubic(p) => sink.AddBezier(&D2D1_BEZIER_SEGMENT {
                    point1: vec2(p[0], p[1]),
                    point2: vec2(p[2], p[3]),
                    point3: vec2(p[4], p[5]),
                }),
                PathCmd::Close => sink.EndFigure(D2D1_FIGURE_END_CLOSED),
            }
        }
        if !closed {
            sink.EndFigure(D2D1_FIGURE_END_OPEN);
        }
        sink.Close()?;
        Ok(geom.cast()?)
    }
}

fn build_rounded_rect(
    factory: &ID2D1Factory,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    radius: f32,
) -> Result<ID2D1Geometry> {
    let rr = D2D1_ROUNDED_RECT {
        rect: D2D_RECT_F {
            left: x,
            top: y,
            right: x + w,
            bottom: y + h,
        },
        radiusX: radius,
        radiusY: radius,
    };
    Ok(unsafe { factory.CreateRoundedRectangleGeometry(&rr)? }.cast()?)
}

struct DibSurface {
    dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    bits: *mut u8,
    width: u32,
    height: u32,
}

impl DibSurface {
    fn new(width: u32, height: u32) -> Result<Self> {
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        unsafe {
            let dc = CreateCompatibleDC(None);
            anyhow::ensure!(!dc.0.is_null(), "CreateCompatibleDC failed for overlay");
            let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
            let bitmap =
                match CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
                    Ok(b) if !bits.is_null() => b,
                    _ => {
                        let _ = DeleteDC(dc);
                        return Err(anyhow!("CreateDIBSection failed for overlay"));
                    }
                };
            let previous = SelectObject(dc, bitmap.into());
            Ok(Self {
                dc,
                bitmap,
                previous,
                bits: bits as *mut u8,
                width,
                height,
            })
        }
    }

    fn pixels(&self) -> &[u8] {
        let len = (self.width * self.height * 4) as usize;
        unsafe { std::slice::from_raw_parts(self.bits, len) }
    }

    fn pixels_mut(&mut self) -> &mut [u8] {
        let len = (self.width * self.height * 4) as usize;
        unsafe { std::slice::from_raw_parts_mut(self.bits, len) }
    }
}

impl Drop for DibSurface {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.previous);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.dc);
        }
    }
}

struct FaceBrushes {
    face: ID2D1LinearGradientBrush,
    border: ID2D1LinearGradientBrush,
    ink: ID2D1SolidColorBrush,
}

struct Keycap {
    geom: ID2D1Geometry,
    rect: D2D_RECT_F,
    label: Vec<u16>,
    bit: u64,
}

struct MouseShapes {
    body: ID2D1Geometry,
    palm: ID2D1Geometry,
    left: ID2D1Geometry,
    right: ID2D1Geometry,
    m4: ID2D1Geometry,
    m5: ID2D1Geometry,
    slot: ID2D1Geometry,
    wheel: ID2D1Geometry,
    scroll_up: ID2D1Geometry,
    scroll_down: ID2D1Geometry,
}

struct Scene {
    style: KeyboardOverlayStyle,
    scale_pct: u32,
    // Everything unpressed, drawn once so a key press only redraws the lit parts.
    idle_layer: Option<ID2D1Bitmap>,
    pal: Palette,
    idle: FaceBrushes,
    active: FaceBrushes,
    body: ID2D1LinearGradientBrush,
    slot: ID2D1SolidColorBrush,
    skirt: ID2D1SolidColorBrush,
    active_skirt: ID2D1SolidColorBrush,
    glow: ID2D1SolidColorBrush,
    lit_scroll: ID2D1SolidColorBrush,
    shadow: ID2D1SolidColorBrush,
    text_shadow: ID2D1SolidColorBrush,
    letter_format: IDWriteTextFormat,
    word_format: IDWriteTextFormat,
    letter_nudge: f32,
    word_nudge: f32,
    keys: Vec<Keycap>,
    mouse: MouseShapes,
}

struct Target {
    rt: ID2D1DCRenderTarget,
    surface: DibSurface,
    scene: Option<Scene>,
}

// Software Direct2D keeps the redraw off the GPU the game is using.
pub struct OverlayRenderer {
    d2d: ID2D1Factory,
    dwrite: IDWriteFactory,
    round_stroke: ID2D1StrokeStyle,
    target: Option<Target>,
    rendered: Option<OverlayFrameKey>,
}

impl OverlayRenderer {
    pub fn new() -> Result<Self> {
        unsafe {
            let d2d: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)
                .context("D2D1CreateFactory failed for overlay")?;
            let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)
                .context("DWriteCreateFactory failed for overlay")?;
            let round_stroke = d2d.CreateStrokeStyle(
                &D2D1_STROKE_STYLE_PROPERTIES {
                    startCap: D2D1_CAP_STYLE_ROUND,
                    endCap: D2D1_CAP_STYLE_ROUND,
                    dashCap: D2D1_CAP_STYLE_ROUND,
                    lineJoin: D2D1_LINE_JOIN_ROUND,
                    miterLimit: 10.0,
                    ..Default::default()
                },
                None,
            )?;
            Ok(Self {
                d2d,
                dwrite,
                round_stroke,
                target: None,
                rendered: None,
            })
        }
    }

    pub fn image(&self) -> Option<(u32, u32, &[u8])> {
        self.rendered?;
        let s = &self.target.as_ref()?.surface;
        Some((s.width, s.height, s.pixels()))
    }

    /// Source DC for UpdateLayeredWindow.
    pub fn image_dc(&self) -> Option<HDC> {
        self.rendered?;
        Some(self.target.as_ref()?.surface.dc)
    }

    /// Returns true when the image was redrawn, false when the cached one still matches.
    pub fn render(&mut self, key: OverlayFrameKey) -> Result<bool> {
        if self.rendered == Some(key) {
            return Ok(false);
        }
        self.rendered = None;
        if let Err(e) = self.draw(key) {
            // D2DERR_RECREATE_TARGET invalidates every brush, so the next call starts clean.
            self.target = None;
            return Err(e);
        }
        self.rendered = Some(key);
        Ok(true)
    }

    fn draw(&mut self, key: OverlayFrameKey) -> Result<()> {
        let (w, h) = key.pixel_size();
        self.ensure_target(w, h)?;
        let mut target = self.target.take().context("Overlay target missing")?;
        let current = target.scene.as_ref().map(|s| (s.style, s.scale_pct));
        if current != Some((key.style, key.scale_pct)) {
            let mut scene = self.build_scene(&target.rt, key)?;
            scene.idle_layer = Some(self.draw_idle_layer(&target.rt, &scene)?);
            target.scene = Some(scene);
        }
        if let Some(scene) = target.scene.as_ref() {
            unsafe {
                target.rt.BeginDraw();
                target.rt.Clear(Some(&D2D1_COLOR_F::default()));
                target.rt.SetTransform(&Matrix3x2::identity());
                if let Some(idle) = &scene.idle_layer {
                    target.rt.DrawBitmap(
                        idle,
                        None,
                        1.0,
                        D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
                        None,
                    );
                }
                self.draw_lit(&target.rt, scene, key.mask);
                target.rt.EndDraw(None, None).context("Overlay EndDraw failed")?;
                let _ = GdiFlush();
            }
        }
        if key.opacity_pct < 100 {
            let q = key.opacity_pct * 256 / 100;
            for px in target.surface.pixels_mut() {
                *px = ((*px as u32 * q) >> 8) as u8;
            }
        }
        self.target = Some(target);
        Ok(())
    }

    fn ensure_target(&mut self, w: u32, h: u32) -> Result<()> {
        if let Some(t) = &self.target {
            if t.surface.width == w && t.surface.height == h {
                return Ok(());
            }
        }
        let surface = DibSurface::new(w, h)?;
        let bounds = RECT {
            left: 0,
            top: 0,
            right: w as i32,
            bottom: h as i32,
        };
        unsafe {
            if let Some(t) = self.target.as_mut() {
                t.rt.BindDC(surface.dc, &bounds)?;
                t.surface = surface;
                return Ok(());
            }
            let rt = self
                .d2d
                .CreateDCRenderTarget(&D2D1_RENDER_TARGET_PROPERTIES {
                    r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
                    pixelFormat: D2D1_PIXEL_FORMAT {
                        format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                    },
                    dpiX: 96.0,
                    dpiY: 96.0,
                    ..Default::default()
                })
                .context("CreateDCRenderTarget failed for overlay")?;
            rt.BindDC(surface.dc, &bounds)?;
            // ClearType needs an opaque background.
            rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            self.target = Some(Target {
                rt,
                surface,
                scene: None,
            });
        }
        Ok(())
    }

    fn text_format(&self, size: f32) -> Result<IDWriteTextFormat> {
        unsafe {
            let f = self.dwrite.CreateTextFormat(
                w!("Segoe UI"),
                None,
                DWRITE_FONT_WEIGHT_SEMI_BOLD,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                size,
                w!("en-us"),
            )?;
            f.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
            f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
            f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
            Ok(f)
        }
    }

    fn build_scene(&self, rt: &ID2D1RenderTarget, key: OverlayFrameKey) -> Result<Scene> {
        let style = key.style;
        let pal = palette(style);
        let solid = |c: Rgba| -> Result<ID2D1SolidColorBrush> {
            Ok(unsafe { rt.CreateSolidColorBrush(&color(c), None)? })
        };
        let gradient = |c: [Rgba; 2]| -> Result<ID2D1LinearGradientBrush> {
            let stops = [
                D2D1_GRADIENT_STOP {
                    position: 0.0,
                    color: color(c[0]),
                },
                D2D1_GRADIENT_STOP {
                    position: 1.0,
                    color: color(c[1]),
                },
            ];
            unsafe {
                let coll =
                    rt.CreateGradientStopCollection(&stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP)?;
                Ok(rt.CreateLinearGradientBrush(
                    &D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES::default(),
                    None,
                    &coll,
                )?)
            }
        };
        let faces = |c: &FaceColors| -> Result<FaceBrushes> {
            Ok(FaceBrushes {
                face: gradient(c.face)?,
                border: gradient(c.border)?,
                ink: solid(c.ink)?,
            })
        };

        let keys = style_keys(style)
            .iter()
            .map(|k| {
                // Half-pixel origin keeps 1 px borders crisp at 100% scale.
                let (x, y, w, h) = (k.x + 0.5, k.y + 0.5, k.w - 1.0, k.h - 1.0);
                Ok(Keycap {
                    geom: build_rounded_rect(&self.d2d, x, y, w, h, pal.radius)?,
                    rect: D2D_RECT_F {
                        left: x,
                        top: y,
                        right: x + w,
                        bottom: y + h,
                    },
                    label: k.label.encode_utf16().collect(),
                    bit: k.bit,
                })
            })
            .collect::<Result<Vec<_>>>()?;

        let compact = style == KeyboardOverlayStyle::CompactKeys;
        let path = |d: &str| build_path(&self.d2d, d);
        let mouse = MouseShapes {
            body: path(MOUSE_BODY)?,
            palm: path(MOUSE_PALM)?,
            left: path(MOUSE_LEFT)?,
            right: path(MOUSE_RIGHT)?,
            m4: path(MOUSE_M4)?,
            m5: path(MOUSE_M5)?,
            slot: build_rounded_rect(&self.d2d, 37.0, 14.6, 22.0, 52.0, 11.0)?,
            wheel: build_rounded_rect(&self.d2d, 42.5, 28.4, 11.0, 24.4, 5.5)?,
            scroll_up: path(if compact { COMPACT_SCROLL_UP } else { SCROLL_UP })?,
            scroll_down: path(if compact { COMPACT_SCROLL_DOWN } else { SCROLL_DOWN })?,
        };

        let (letter_size, word_size) = if compact { (16.0, 12.0) } else { (19.0, 13.0) };
        Ok(Scene {
            style,
            scale_pct: key.scale_pct,
            idle_layer: None,
            idle: faces(&pal.idle)?,
            active: faces(&pal.active)?,
            body: gradient(pal.body)?,
            slot: solid(pal.slot)?,
            skirt: solid(pal.skirt)?,
            active_skirt: solid(pal.active_skirt)?,
            glow: solid(pal.glow)?,
            lit_scroll: solid((0xFFFFFF, 1.0))?,
            shadow: solid((0x000000, 1.0))?,
            text_shadow: solid(pal.text_shadow)?,
            letter_format: self.text_format(letter_size)?,
            word_format: self.text_format(word_size)?,
            // Segoe UI centers its line box, which leaves capitals about 6% of an em low.
            letter_nudge: -0.06 * letter_size,
            word_nudge: -0.06 * word_size,
            keys,
            mouse,
            pal,
        })
    }

    unsafe fn draw_glow(&self, rt: &ID2D1RenderTarget, s: &Scene, geom: &ID2D1Geometry, reach: f32) {
        const RINGS: [(f32, f32); 6] = [
            (1.0, 0.05),
            (0.82, 0.06),
            (0.64, 0.08),
            (0.46, 0.11),
            (0.30, 0.15),
            (0.16, 0.22),
        ];
        for (spread, alpha) in RINGS {
            s.glow.SetOpacity(alpha);
            rt.DrawGeometry(geom, &s.glow, reach * 2.0 * spread, &self.round_stroke);
        }
        s.glow.SetOpacity(1.0);
    }

    unsafe fn draw_shadow(&self, rt: &ID2D1RenderTarget, s: &Scene, geom: &ID2D1Geometry, reach: f32) {
        for (spread, alpha) in [(1.0, 0.05), (0.62, 0.07), (0.3, 0.10)] {
            s.shadow.SetOpacity(alpha);
            rt.DrawGeometry(geom, &s.shadow, reach * 2.0 * spread, &self.round_stroke);
        }
    }

    unsafe fn draw_face(
        &self,
        rt: &ID2D1RenderTarget,
        b: &FaceBrushes,
        geom: &ID2D1Geometry,
        top: f32,
        bottom: f32,
        border_w: f32,
    ) {
        for brush in [&b.face, &b.border] {
            brush.SetStartPoint(vec2(0.0, top));
            brush.SetEndPoint(vec2(0.0, bottom));
        }
        rt.FillGeometry(geom, &b.face, None);
        rt.DrawGeometry(geom, &b.border, border_w, &self.round_stroke);
    }

    fn draw_idle_layer(&self, rt: &ID2D1RenderTarget, s: &Scene) -> Result<ID2D1Bitmap> {
        unsafe {
            let layer = rt.CreateCompatibleRenderTarget(
                None,
                None,
                None,
                D2D1_COMPATIBLE_RENDER_TARGET_OPTIONS_NONE,
            )?;
            layer.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            layer.BeginDraw();
            layer.Clear(Some(&D2D1_COLOR_F::default()));

            layer.SetTransform(&s.at(0.0, s.pal.depth, 1.0));
            for k in &s.keys {
                self.draw_shadow(&layer, s, &k.geom, 5.0);
            }
            for k in &s.keys {
                self.draw_key(&layer, s, k, false);
            }

            let line = s.mouse_line();
            layer.SetTransform(&s.mouse_transform());
            self.draw_mouse_idle(&layer, s, line);
            for (geom, transform, _) in s.chevrons() {
                layer.SetTransform(&transform);
                self.draw_chevron(&layer, s, geom, false);
            }
            layer.EndDraw(None, None).context("Overlay idle layer failed")?;
            Ok(layer.GetBitmap()?)
        }
    }

    unsafe fn draw_lit(&self, rt: &ID2D1RenderTarget, s: &Scene, mask: u64) {
        let on = |bit: u64| mask & bit != 0;
        rt.SetTransform(&s.at(0.0, 0.0, 1.0));
        for k in s.keys.iter().filter(|k| on(k.bit)) {
            self.draw_glow(rt, s, &k.geom, 11.0);
        }
        for k in s.keys.iter().filter(|k| on(k.bit)) {
            self.draw_key(rt, s, k, true);
        }

        let line = s.mouse_line();
        rt.SetTransform(&s.mouse_transform());
        for p in s.mouse.buttons().iter().filter(|p| on(p.bit)) {
            self.draw_glow(rt, s, p.geom, 9.0 * line.min(1.6));
        }
        for p in s.mouse.buttons().iter().filter(|p| on(p.bit)) {
            self.draw_face(rt, &s.active, p.geom, p.top, p.bottom, line);
        }
        for (geom, transform, bit) in s.chevrons() {
            if on(bit) {
                rt.SetTransform(&transform);
                self.draw_chevron(rt, s, geom, true);
            }
        }
    }

    unsafe fn draw_key(&self, rt: &ID2D1RenderTarget, s: &Scene, k: &Keycap, active: bool) {
        let (faces, skirt) = if active {
            (&s.active, &s.active_skirt)
        } else {
            (&s.idle, &s.skirt)
        };
        if s.pal.depth > 0.0 {
            rt.SetTransform(&s.at(0.0, s.pal.depth, 1.0));
            rt.FillGeometry(&k.geom, skirt, None);
        }
        rt.SetTransform(&s.at(0.0, 0.0, 1.0));
        self.draw_face(rt, faces, &k.geom, k.rect.top, k.rect.bottom, 1.2);

        let (fmt, nudge) = if k.label.len() == 1 {
            (&s.letter_format, s.letter_nudge)
        } else {
            (&s.word_format, s.word_nudge)
        };
        let text = |dy: f32, brush: &ID2D1SolidColorBrush| {
            let r = D2D_RECT_F {
                top: k.rect.top + dy,
                bottom: k.rect.bottom + dy,
                ..k.rect
            };
            rt.DrawText(
                &k.label,
                fmt,
                &r,
                brush,
                D2D1_DRAW_TEXT_OPTIONS_NONE,
                DWRITE_MEASURING_MODE_NATURAL,
            );
        };
        if !(active && s.style == KeyboardOverlayStyle::MinimalGlass) {
            text(nudge + 1.0, &s.text_shadow);
        }
        text(nudge, &faces.ink);
    }

    unsafe fn draw_mouse_idle(&self, rt: &ID2D1RenderTarget, s: &Scene, line: f32) {
        let m = &s.mouse;
        self.draw_shadow(rt, s, &m.body, 5.0 * line.min(1.6));
        s.body.SetStartPoint(vec2(0.0, 0.0));
        s.body.SetEndPoint(vec2(0.0, MOUSE_H));
        rt.FillGeometry(&m.body, &s.body, None);
        s.idle.border.SetStartPoint(vec2(0.0, 0.0));
        s.idle.border.SetEndPoint(vec2(0.0, MOUSE_H));
        rt.DrawGeometry(&m.body, &s.idle.border, 1.2 * line, &self.round_stroke);
        self.draw_face(rt, &s.idle, &m.palm, 66.0, MOUSE_H, 0.8 * line);
        rt.FillGeometry(&m.slot, &s.slot, None);
        for p in m.buttons() {
            self.draw_face(rt, &s.idle, p.geom, p.top, p.bottom, line);
        }
    }

    unsafe fn draw_chevron(
        &self,
        rt: &ID2D1RenderTarget,
        s: &Scene,
        geom: &ID2D1Geometry,
        active: bool,
    ) {
        const WIDTH: f32 = 2.4;
        if active {
            self.draw_glow(rt, s, geom, 9.0);
            rt.DrawGeometry(geom, &s.glow, WIDTH + 2.4, &self.round_stroke);
            rt.DrawGeometry(geom, &s.lit_scroll, WIDTH, &self.round_stroke);
        } else {
            s.shadow.SetOpacity(0.30);
            rt.DrawGeometry(geom, &s.shadow, WIDTH + 1.6, &self.round_stroke);
            s.idle.ink.SetOpacity(0.45);
            rt.DrawGeometry(geom, &s.idle.ink, WIDTH * 0.8, &self.round_stroke);
            s.idle.ink.SetOpacity(1.0);
        }
    }
}

struct MouseButton<'a> {
    geom: &'a ID2D1Geometry,
    bit: u64,
    top: f32,
    bottom: f32,
}

impl MouseShapes {
    fn buttons(&self) -> [MouseButton<'_>; 5] {
        [
            (&self.left, KEY_BIT_LMB, 3.0, 73.0),
            (&self.right, KEY_BIT_RMB, 3.0, 73.0),
            (&self.m5, KEY_BIT_M5, 59.0, 83.0),
            (&self.m4, KEY_BIT_M4, 85.0, 110.0),
            (&self.wheel, KEY_BIT_MMB, 28.0, 53.0),
        ]
        .map(|(geom, bit, top, bottom)| MouseButton {
            geom,
            bit,
            top,
            bottom,
        })
    }
}

impl Scene {
    fn at(&self, x: f32, y: f32, k: f32) -> Matrix3x2 {
        let scale = self.scale_pct as f32 / 100.0;
        Matrix3x2 {
            M11: scale * k,
            M12: 0.0,
            M21: 0.0,
            M22: scale * k,
            M31: x * scale,
            M32: y * scale,
        }
    }

    fn compact(&self) -> bool {
        self.style == KeyboardOverlayStyle::CompactKeys
    }

    fn mouse_transform(&self) -> Matrix3x2 {
        if self.compact() {
            self.at(341.0, 11.6, COMPACT_MOUSE_SCALE)
        } else {
            self.at(320.0, 14.5, 1.0)
        }
    }

    /// Stroke width that stays one overlay pixel after the mouse is scaled down.
    fn mouse_line(&self) -> f32 {
        if self.compact() {
            1.0 / COMPACT_MOUSE_SCALE
        } else {
            1.0
        }
    }

    fn chevrons(&self) -> [(&ID2D1Geometry, Matrix3x2, u64); 2] {
        let (up, down) = if self.compact() {
            let x = 341.0 + MOUSE_W * COMPACT_MOUSE_SCALE + 7.0;
            (self.at(x, 26.0, 1.0), self.at(x, 44.0, 1.0))
        } else {
            (self.mouse_transform(), self.mouse_transform())
        };
        [
            (&self.mouse.scroll_up, up, KEY_BIT_SCROLL_UP),
            (&self.mouse.scroll_down, down, KEY_BIT_SCROLL_DOWN),
        ]
    }
}

pub struct OverlayImage {
    pub key: OverlayFrameKey,
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

#[derive(Default)]
struct WorkerState {
    wanted: Option<OverlayFrameKey>,
    image: Option<Arc<OverlayImage>>,
    stop: bool,
}

// A redraw takes milliseconds, so it stays off the capture thread; frames keep the last image until it lands.
pub struct OverlayWorker {
    shared: Arc<(Mutex<WorkerState>, Condvar)>,
    requested: Option<OverlayFrameKey>,
    thread: Option<JoinHandle<()>>,
}

impl OverlayWorker {
    pub fn start() -> Result<Self> {
        let shared = Arc::new((Mutex::new(WorkerState::default()), Condvar::new()));
        let worker_shared = Arc::clone(&shared);
        let thread = thread::Builder::new()
            .name("overlay-render".to_string())
            .spawn(move || Self::run(&worker_shared))
            .context("Failed to spawn overlay-render thread")?;
        Ok(Self {
            shared,
            requested: None,
            thread: Some(thread),
        })
    }

    fn run(shared: &(Mutex<WorkerState>, Condvar)) {
        let (state, wake) = shared;
        let mut renderer: Option<OverlayRenderer> = None;
        loop {
            let key = {
                let mut st = state.lock();
                loop {
                    if st.stop {
                        return;
                    }
                    if let Some(k) = st.wanted.take() {
                        break k;
                    }
                    wake.wait(&mut st);
                }
            };
            match Self::render_image(&mut renderer, key) {
                Ok(img) => state.lock().image = Some(Arc::new(img)),
                Err(e) => tracing::warn!("Keyboard overlay redraw failed: {}", e),
            }
        }
    }

    fn render_image(
        renderer: &mut Option<OverlayRenderer>,
        key: OverlayFrameKey,
    ) -> Result<OverlayImage> {
        if renderer.is_none() {
            *renderer = Some(OverlayRenderer::new()?);
        }
        let r = renderer.as_mut().context("Overlay renderer missing")?;
        r.render(key)?;
        let (width, height, px) = r.image().context("Overlay image missing")?;
        Ok(OverlayImage {
            key,
            width,
            height,
            bgra: px.to_vec(),
        })
    }

    pub fn request(&mut self, key: OverlayFrameKey) {
        if self.requested == Some(key) {
            return;
        }
        self.requested = Some(key);
        self.shared.0.lock().wanted = Some(key);
        self.shared.1.notify_one();
    }

    pub fn latest(&self) -> Option<Arc<OverlayImage>> {
        self.shared.0.lock().image.clone()
    }
}

impl Drop for OverlayWorker {
    fn drop(&mut self) {
        self.shared.0.lock().stop = true;
        self.shared.1.notify_one();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STYLES: [KeyboardOverlayStyle; 3] = [
        KeyboardOverlayStyle::ObsidianCrimson,
        KeyboardOverlayStyle::MinimalGlass,
        KeyboardOverlayStyle::CompactKeys,
    ];

    fn frame(style: KeyboardOverlayStyle, mask: u64, opacity: f32, scale: f32) -> OverlayFrameKey {
        OverlayFrameKey::new(
            &KeyboardOverlayConfig {
                style,
                opacity,
                scale,
                ..Default::default()
            },
            mask,
        )
    }

    fn pixels(r: &mut OverlayRenderer, key: OverlayFrameKey) -> (u32, u32, Vec<u8>) {
        r.render(key).unwrap();
        let (w, h, px) = r.image().unwrap();
        (w, h, px.to_vec())
    }

    #[test]
    fn every_input_changes_the_picture_in_every_style() {
        let mut r = OverlayRenderer::new().unwrap();
        for style in STYLES {
            let (w, h, idle) = pixels(&mut r, frame(style, 0, 1.0, 1.0));
            assert_eq!((w, h), overlay_canvas_dimensions(style));
            let bits = visible_key_bits(style);
            for bit in (0..64).map(|i| 1u64 << i).filter(|b| bits & b != 0) {
                let (_, _, lit) = pixels(&mut r, frame(style, bit, 1.0, 1.0));
                assert_ne!(idle, lit, "bit {:#x} draws nothing in {:?}", bit, style);
            }
        }
    }

    #[test]
    fn floats_without_an_outer_box_and_with_smooth_edges() {
        let mut r = OverlayRenderer::new().unwrap();
        for style in STYLES {
            let (w, h, px) = pixels(&mut r, frame(style, 0, 1.0, 1.0));
            let alpha = |x: u32, y: u32| px[((y * w + x) * 4 + 3) as usize];
            for (x, y) in [(0, 0), (w - 1, 0), (0, h - 1), (w - 1, h - 1), (w / 2, 0)] {
                assert_eq!(alpha(x, y), 0, "{:?} paints its canvas edge", style);
            }
            let partial = px.chunks_exact(4).filter(|p| p[3] > 0 && p[3] < 200).count();
            assert!(partial > 400, "{:?} has hard edges ({} soft px)", style, partial);
            assert!(
                px.chunks_exact(4).all(|p| p[0].max(p[1]).max(p[2]) <= p[3]),
                "{:?} is not premultiplied",
                style
            );
        }
    }

    #[test]
    fn unchanged_input_reuses_the_cached_image() {
        let mut r = OverlayRenderer::new().unwrap();
        let style = KeyboardOverlayStyle::CompactKeys;
        assert!(r.render(frame(style, KEY_BIT_W, 0.9, 1.0)).unwrap());
        assert!(!r.render(frame(style, KEY_BIT_W, 0.9, 1.0)).unwrap());
        // Compact has no Q key.
        assert!(!r.render(frame(style, KEY_BIT_W | KEY_BIT_Q, 0.9, 1.0)).unwrap());
        assert!(r.render(frame(style, KEY_BIT_SCROLL_UP, 0.9, 1.0)).unwrap());
        assert!(r.render(frame(style, KEY_BIT_SCROLL_UP, 0.5, 1.0)).unwrap());
    }

    #[test]
    fn worker_delivers_the_newest_request() {
        let mut worker = OverlayWorker::start().unwrap();
        let style = KeyboardOverlayStyle::ObsidianCrimson;
        for mask in [0, KEY_BIT_W, KEY_BIT_W | KEY_BIT_LMB] {
            worker.request(frame(style, mask, 1.0, 1.0));
        }
        let want = frame(style, KEY_BIT_W | KEY_BIT_LMB, 1.0, 1.0);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while worker.latest().map(|i| i.key) != Some(want) {
            assert!(std::time::Instant::now() < deadline, "overlay image never arrived");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn scale_resizes_and_opacity_fades() {
        let mut r = OverlayRenderer::new().unwrap();
        let style = KeyboardOverlayStyle::ObsidianCrimson;
        let (bw, bh) = overlay_canvas_dimensions(style);
        let peak = |px: &[u8]| px.chunks_exact(4).map(|p| p[3]).max().unwrap();

        let (w, h, full) = pixels(&mut r, frame(style, 0, 1.0, 1.5));
        assert_eq!((w, h), ((bw * 3).div_ceil(2), (bh * 3).div_ceil(2)));
        let (_, _, half) = pixels(&mut r, frame(style, 0, 0.5, 1.5));
        assert!(peak(&full) > 240);
        assert!((110..=130).contains(&peak(&half)));
    }

    #[test]
    fn path_parser_rejects_malformed_data() {
        assert_eq!(parse_path("M 1,2 L 3,4 Z").unwrap().len(), 3);
        assert!(parse_path("M 1").is_err());
        assert!(parse_path("Q 1,2 3,4").is_err());
    }
}
