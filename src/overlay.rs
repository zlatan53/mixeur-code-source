//! Le signe à l'écran quand on coupe ou rouvre le micro, par-dessus les jeux.
//!
//! Une petite fenêtre Windows transparente : les clics passent au travers et elle ne prend
//! jamais le clavier. Elle n'existe que pendant qu'on la voit. (Un jeu en plein écran
//! « exclusif » la cache ; en fenêtré sans bordure, elle se voit.)

use std::sync::mpsc;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, POINT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::w;

use crate::lang::tr;
use crate::{motion, theme};

enum Cmd {
    State { muted: bool, announce: bool },
    Badge(bool),
    NoMic,
}

pub struct Overlay {
    tx: Option<mpsc::Sender<Cmd>>,
    thread_id: u32,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Overlay {
    pub fn start(badge: bool) -> Overlay {
        let (tx, rx) = mpsc::channel();
        let (id_tx, id_rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("overlay".into())
            .spawn(move || run(rx, id_tx, badge))
            .ok();
        Overlay {
            tx: Some(tx),
            thread_id: id_rx.recv().unwrap_or(0),
            thread,
        }
    }

    fn send(&self, c: Cmd) {
        if let Some(tx) = &self.tx
            && tx.send(c).is_ok()
        {
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_APP, WPARAM(0), LPARAM(0));
            }
        }
    }

    /// `announce` : l'écrire en toutes lettres un instant.
    pub fn set(&self, muted: bool, announce: bool) {
        self.send(Cmd::State { muted, announce });
    }

    pub fn set_badge(&self, on: bool) {
        self.send(Cmd::Badge(on));
    }

    /// La touche a servi, mais aucun micro n'est branché sur Mixeur.
    pub fn no_mic(&self) {
        self.send(Cmd::NoMic);
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

// ───────────────────────── quoi montrer ─────────────────────────

#[derive(Clone, Copy, Debug, PartialEq)]
enum View {
    /// Le petit rond, tant que le micro est coupé.
    Badge,
    Muted,
    Live,
    NoMic,
}

const MESSAGE: Duration = Duration::from_millis(1600);
const FADE: f32 = 0.14;

struct Model {
    muted: bool,
    badge: bool,
    message: Option<(View, Instant)>,
    shown: Option<View>,
    alpha: f32,
}

impl Model {
    fn new(badge: bool) -> Model {
        Model {
            muted: false,
            badge,
            message: None,
            shown: None,
            alpha: 0.0,
        }
    }

    fn receive(&mut self, c: Cmd, now: Instant) {
        match c {
            Cmd::State { muted, announce } => {
                self.muted = muted;
                self.message = announce
                    .then_some((if muted { View::Muted } else { View::Live }, now + MESSAGE));
            }
            Cmd::Badge(on) => self.badge = on,
            Cmd::NoMic => self.message = Some((View::NoMic, now + MESSAGE)),
        }
    }

    /// Avance le fondu de `dt` secondes, et rend le délai avant la prochaine étape.
    fn step(&mut self, now: Instant, dt: f32) -> Option<Duration> {
        self.message = self.message.filter(|(_, end)| now < *end);
        let wanted = match self.message {
            Some((v, _)) => Some(v),
            None => (self.muted && self.badge).then_some(View::Badge),
        };
        if wanted.is_some() {
            self.shown = wanted;
        }
        let goal = if wanted.is_some() { 1.0 } else { 0.0 };
        let d = if motion::enabled() { dt / FADE } else { 1.0 };
        self.alpha += (goal - self.alpha).clamp(-d, d);
        if self.alpha != goal {
            return Some(Duration::from_millis(15));
        }
        if goal == 0.0 {
            self.shown = None;
            return None;
        }
        Some(match self.message {
            Some((_, end)) => end - now,
            // Le rond suit l'écran où on joue, et repasse au-dessus du jeu.
            None => Duration::from_secs(2),
        })
    }
}

// ───────────────────────── le fil ─────────────────────────

fn run(rx: mpsc::Receiver<Cmd>, id_tx: mpsc::Sender<u32>, badge: bool) {
    unsafe {
        let mut msg = MSG::default();
        // Crée la file de messages du fil avant d'annoncer son identifiant.
        let _ = PeekMessageW(&mut msg, None, WM_USER, WM_USER, PM_NOREMOVE);
        let _ = id_tx.send(GetCurrentThreadId());
        let mut model = Model::new(badge);
        let mut window: Option<Window> = None;
        let mut last = Instant::now();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            match msg.message {
                WM_APP | WM_TIMER => {}
                _ => {
                    DispatchMessageW(&msg);
                    continue;
                }
            }
            let now = Instant::now();
            while let Ok(c) = rx.try_recv() {
                model.receive(c, now);
            }
            let dt = last.elapsed().as_secs_f32().min(0.03);
            last = now;
            let next = model.step(now, dt);
            match (model.shown, next) {
                (Some(view), Some(wait)) => {
                    if window.is_none() {
                        window = Window::open();
                    }
                    if let Some(w) = &mut window {
                        w.show(view, model.alpha);
                        SetTimer(Some(w.hwnd), 1, (wait.as_millis() as u32).max(10), None);
                    }
                }
                _ => window = None,
            }
        }
    }
}

struct Window {
    hwnd: HWND,
    image: Option<(View, u32, Image)>,
}

impl Window {
    fn open() -> Option<Window> {
        unsafe extern "system" fn wndproc(
            h: HWND,
            m: u32,
            w: WPARAM,
            l: LPARAM,
        ) -> windows::Win32::Foundation::LRESULT {
            unsafe { DefWindowProcW(h, m, w, l) }
        }
        unsafe {
            let module = GetModuleHandleW(None).ok()?;
            let class = w!("Mixeur.Overlay");
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: module.into(),
                lpszClassName: class,
                ..Default::default()
            });
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED
                    | WS_EX_TRANSPARENT
                    | WS_EX_TOPMOST
                    | WS_EX_NOACTIVATE
                    | WS_EX_TOOLWINDOW,
                class,
                w!("Mixeur"),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                Some(module.into()),
                None,
            )
            .ok()?;
            Some(Window { hwnd, image: None })
        }
    }

    /// En haut au milieu de l'écran de la fenêtre active.
    fn show(&mut self, view: View, alpha: f32) {
        unsafe {
            let monitor = MonitorFromWindow(GetForegroundWindow(), MONITOR_DEFAULTTOPRIMARY);
            let (mut dpi, mut dpi_y) = (96, 96);
            let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y);
            let mut info = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if !GetMonitorInfoW(monitor, &mut info).as_bool() {
                return;
            }
            if !matches!(&self.image, Some((v, d, _)) if (*v, *d) == (view, dpi)) {
                self.image = Some((view, dpi, draw(view, dpi as f32 / 96.0)));
            }
            let Some((_, _, img)) = &self.image else { return };
            let r = info.rcMonitor;
            let at = POINT {
                x: (r.left + r.right - img.w as i32) / 2,
                y: r.top + (14.0 * dpi as f32 / 96.0) as i32,
            };
            img.put(self.hwnd, at, (alpha * 255.0) as u8);
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

// ───────────────────────── le dessin ─────────────────────────

/// Une image BGRA prémultipliée, de haut en bas.
struct Image {
    w: usize,
    h: usize,
    px: Vec<u8>,
}

fn dib(dc: HDC, w: usize, h: usize) -> Option<(HBITMAP, *mut u8)> {
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w as i32,
            biHeight: -(h as i32),
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits = std::ptr::null_mut();
    let b = unsafe { CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) }.ok()?;
    Some((b, bits as *mut u8))
}

impl Image {
    fn put(&self, hwnd: HWND, at: POINT, alpha: u8) {
        unsafe {
            let dc = CreateCompatibleDC(None);
            if let Some((bmp, bits)) = dib(dc, self.w, self.h) {
                std::ptr::copy_nonoverlapping(self.px.as_ptr(), bits, self.px.len());
                let old = SelectObject(dc, bmp.into());
                let blend = BLENDFUNCTION {
                    BlendOp: AC_SRC_OVER as u8,
                    SourceConstantAlpha: alpha,
                    AlphaFormat: AC_SRC_ALPHA as u8,
                    ..Default::default()
                };
                let size = SIZE {
                    cx: self.w as i32,
                    cy: self.h as i32,
                };
                let _ = UpdateLayeredWindow(
                    hwnd,
                    None,
                    Some(&at),
                    Some(&size),
                    Some(dc),
                    Some(&POINT::default()),
                    COLORREF(0),
                    Some(&blend),
                    ULW_ALPHA,
                );
                SelectObject(dc, old);
                let _ = DeleteObject(bmp.into());
            }
            let _ = DeleteDC(dc);
        }
    }

    /// Pose une couleur avec une couverture de 0 à 1.
    fn over(&mut self, x: usize, y: usize, c: [u8; 3], a: f32) {
        let p = &mut self.px[(y * self.w + x) * 4..][..4];
        for (k, v) in [c[2], c[1], c[0], 255].into_iter().enumerate() {
            p[k] = (v as f32 * a + p[k] as f32 * (1.0 - a)).round() as u8;
        }
    }

    /// Remplit la forme décrite par `dist` : distance au bord en pixels, négative dedans.
    fn shape(&mut self, c: [u8; 3], opacity: f32, dist: impl Fn(f32, f32) -> f32) {
        for y in 0..self.h {
            for x in 0..self.w {
                let a = (0.5 - dist(x as f32 + 0.5, y as f32 + 0.5)).clamp(0.0, 1.0);
                if a > 0.0 {
                    self.over(x, y, c, a * opacity);
                }
            }
        }
    }
}

/// Distance à un segment épais aux bouts ronds.
fn segment(p: (f32, f32), a: (f32, f32), b: (f32, f32), radius: f32) -> f32 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let t = (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
    (p.0 - a.0 - t * dx).hypot(p.1 - a.1 - t * dy) - radius
}

/// Un texte en blanc sur noir : (largeur, hauteur, couverture de chaque pixel).
fn text_mask(text: &str, px: f32) -> (usize, usize, Vec<f32>) {
    let wide: Vec<u16> = text.encode_utf16().collect();
    unsafe {
        let dc = CreateCompatibleDC(None);
        let font = CreateFontW(
            -(px.round() as i32),
            0,
            0,
            0,
            600,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            // Pas ClearType : ses franges colorées ne vont pas sur un fond transparent.
            ANTIALIASED_QUALITY,
            0,
            w!("Segoe UI"),
        );
        let old_font = SelectObject(dc, font.into());
        let mut size = SIZE::default();
        let _ = GetTextExtentPoint32W(dc, &wide, &mut size);
        let (w, h) = (size.cx.max(1) as usize, size.cy.max(1) as usize);
        let mut mask = vec![0.0; w * h];
        if let Some((bmp, bits)) = dib(dc, w, h) {
            let old = SelectObject(dc, bmp.into());
            SetBkMode(dc, TRANSPARENT);
            SetTextColor(dc, COLORREF(0x00ff_ffff));
            let _ = TextOutW(dc, 0, 0, &wide);
            let _ = GdiFlush();
            let raw = std::slice::from_raw_parts(bits, w * h * 4);
            for (m, p) in mask.iter_mut().zip(raw.chunks_exact(4)) {
                *m = p[1] as f32 / 255.0;
            }
            SelectObject(dc, old);
            let _ = DeleteObject(bmp.into());
        }
        SelectObject(dc, old_font);
        let _ = DeleteObject(font.into());
        let _ = DeleteDC(dc);
        (w, h, mask)
    }
}

/// `k` : agrandissement de l'écran (1 = 100 %).
fn draw(view: View, k: f32) -> Image {
    let rgb = |c: eframe::egui::Color32| [c.r(), c.g(), c.b()];
    let (text, color, slashed) = match view {
        View::Badge => (None, rgb(theme::DANGER), true),
        View::Muted => (Some(tr("Micro coupé")), rgb(theme::DANGER), true),
        View::Live => (Some(tr("Micro ouvert")), theme::accent_rgb(), false),
        View::NoMic => (
            Some(tr("Aucun micro branché sur Mixeur")),
            rgb(theme::TEXT_MUTED),
            true,
        ),
    };
    let back = rgb(theme::SURFACE);
    let mask = text.map(|t| text_mask(t, 14.0 * k));
    let h = (if text.is_some() { 38.0 } else { 30.0 } * k).round();
    let w = match &mask {
        Some((tw, _, _)) => (h + *tw as f32 + 14.0 * k).round(),
        None => h,
    };
    let mut img = Image {
        w: w as usize,
        h: h as usize,
        px: vec![0; w as usize * h as usize * 4],
    };
    let radius = if text.is_some() { 10.0 * k } else { h / 2.0 };
    let plate = move |x: f32, y: f32| {
        let dx = (x - w / 2.0).abs() - (w / 2.0 - radius);
        let dy = (y - h / 2.0).abs() - (h / 2.0 - radius);
        dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - radius
    };
    img.shape(back, 0.94, plate);
    let line = k.max(1.0);
    img.shape(rgb(theme::BORDER_STRONG), 0.9, |x, y| {
        let d = plate(x, y);
        d.max(-line - d)
    });

    // Le micro : la capsule, l'arceau, le pied, et la barre quand il est coupé.
    let (cx, cy) = (h / 2.0, h / 2.0);
    let at = move |x: f32, y: f32| ((x - cx) / k, (y - cy) / k);
    img.shape(color, 1.0, |x, y| {
        let p = at(x, y);
        let capsule = segment(p, (0.0, -4.6), (0.0, -0.6), 2.9);
        let ring = ((p.0.hypot(p.1 + 0.6) - 5.4).abs() - 0.8).max(-0.6 - p.1);
        let foot = segment(p, (0.0, 5.0), (0.0, 7.2), 0.8);
        capsule.min(ring).min(foot) * k
    });
    if slashed {
        // Un liseré de la couleur du fond détache la barre du micro.
        let bar = move |x, y, r| segment(at(x, y), (-6.4, -6.6), (6.4, 6.8), r) * k;
        img.shape(back, 1.0, |x, y| bar(x, y, 2.2));
        img.shape(color, 1.0, |x, y| bar(x, y, 0.9));
    }
    if let Some((tw, th, m)) = mask {
        let (x0, y0) = (h as usize, (h as usize).saturating_sub(th) / 2);
        for y in 0..th.min(img.h - y0) {
            for x in 0..tw.min(img.w - x0) {
                img.over(x0 + x, y0 + y, rgb(theme::TEXT), m[y * tw + x]);
            }
        }
    }
    img
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fait avancer le temps de `ms`, image par image.
    fn pass(m: &mut Model, now: &mut Instant, ms: u64) -> Option<Duration> {
        let mut next = None;
        for _ in 0..ms / 15 {
            *now += Duration::from_millis(15);
            next = m.step(*now, 0.015);
        }
        next
    }

    #[test]
    fn says_it_then_leaves_a_badge_until_the_mic_is_back() {
        let mut now = Instant::now();
        let mut m = Model::new(true);
        let state = |muted| Cmd::State { muted, announce: true };
        m.receive(state(true), now);
        pass(&mut m, &mut now, 300);
        assert_eq!((m.shown, m.alpha), (Some(View::Muted), 1.0));
        pass(&mut m, &mut now, 2000);
        assert_eq!((m.shown, m.alpha), (Some(View::Badge), 1.0));
        m.receive(state(false), now);
        pass(&mut m, &mut now, 300);
        assert_eq!(m.shown, Some(View::Live));
        assert_eq!(pass(&mut m, &mut now, 2000), None, "plus rien à faire : le fil dort");
        assert_eq!(m.shown, None);
    }

    #[test]
    fn badge_can_be_turned_off() {
        let mut now = Instant::now();
        let mut m = Model::new(false);
        m.receive(Cmd::State { muted: true, announce: false }, now);
        pass(&mut m, &mut now, 300);
        assert_eq!(m.shown, None);
        m.receive(Cmd::Badge(true), now);
        pass(&mut m, &mut now, 300);
        assert_eq!(m.shown, Some(View::Badge));
    }

    #[test]
    fn drawings_are_transparent_outside_and_premultiplied() {
        for view in [View::Badge, View::Muted, View::Live, View::NoMic] {
            for k in [1.0, 1.25, 2.0] {
                let img = draw(view, k);
                assert_eq!(img.px[3], 0, "coin opaque");
                assert!(img.px.chunks_exact(4).all(|p| p[..3].iter().all(|c| *c <= p[3])));
            }
        }
    }

    /// Les quatre signes sur un fond gris, dans target/overlay.bmp.
    /// `cargo test -p mixeur overlay_picture -- --ignored`
    #[test]
    #[ignore]
    fn overlay_picture() {
        let (w, h) = (640usize, 420usize);
        let mut out = vec![110u8; w * h * 3];
        let mut y0 = 12;
        for view in [View::Muted, View::Live, View::NoMic, View::Badge] {
            let img = draw(view, 2.0);
            for y in 0..img.h {
                for x in 0..img.w.min(w - 12) {
                    let p = &img.px[(y * img.w + x) * 4..][..4];
                    let q = &mut out[((h - 1 - y0 - y) * w + x + 12) * 3..][..3];
                    for c in 0..3 {
                        q[c] = (p[c] as u32 + q[c] as u32 * (255 - p[3] as u32) / 255) as u8;
                    }
                }
            }
            y0 += img.h + 14;
        }
        let mut f = b"BM".to_vec();
        for v in [54 + out.len() as u32, 0, 54, 40, w as u32, h as u32] {
            f.extend(v.to_le_bytes());
        }
        f.extend([1, 0, 24, 0]);
        f.extend([0u8; 24]);
        f.extend(out);
        std::fs::write(concat!(env!("CARGO_MANIFEST_DIR"), "/target/overlay.bmp"), f).unwrap();
    }
}
