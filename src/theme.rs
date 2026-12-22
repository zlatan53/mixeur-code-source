//! Thème visuel : quasi-noir, bordures fines, un seul accent.
//! Toutes les couleurs de l'appli viennent d'ici.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use eframe::egui::{
    self, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Shadow, Stroke,
    TextStyle, Visuals, vec2,
};

const fn rgb(r: u8, g: u8, b: u8) -> Color32 {
    Color32::from_rgb(r, g, b)
}

pub const BG: Color32 = rgb(0x0c, 0x0c, 0x0e);
pub const SURFACE: Color32 = rgb(0x12, 0x12, 0x15);
pub const SURFACE_2: Color32 = rgb(0x18, 0x18, 0x1c);
pub const SURFACE_3: Color32 = rgb(0x20, 0x20, 0x25);
pub const BORDER: Color32 = rgb(0x24, 0x24, 0x2a);
pub const BORDER_STRONG: Color32 = rgb(0x34, 0x34, 0x3b);
pub const GRID: Color32 = rgb(0x1c, 0x1c, 0x21);

pub const TEXT: Color32 = rgb(0xec, 0xec, 0xef);
pub const TEXT_MUTED: Color32 = rgb(0x8e, 0x8e, 0x96);
pub const TEXT_FAINT: Color32 = rgb(0x58, 0x58, 0x60);

/// Couleur d'accent : réglable dans les Réglages, donc pas une constante. Rangée dans un
/// atomique (0xRRGGBB) : lue partout, sans verrou, à chaque image.
static ACCENT_RGB: AtomicU32 = AtomicU32::new(0xff6a3d);

/// Les couleurs proposées (nom, RVB). La première est celle par défaut.
pub const PALETTE: [(&str, [u8; 3]); 10] = [
    ("Braise", [0xff, 0x6a, 0x3d]),
    ("Ambre", [0xff, 0xb0, 0x20]),
    ("Citron", [0xd4, 0xe1, 0x57]),
    ("Menthe", [0x34, 0xd3, 0x99]),
    ("Turquoise", [0x1f, 0xd1, 0xc1]),
    ("Azur", [0x2f, 0xa8, 0xff]),
    ("Indigo", [0x6a, 0x7d, 0xff]),
    ("Violet", [0x9b, 0x6c, 0xff]),
    ("Fuchsia", [0xe8, 0x4c, 0xd8]),
    ("Corail", [0xff, 0x5c, 0x7a]),
];

pub fn accent() -> Color32 {
    let v = ACCENT_RGB.load(Ordering::Relaxed);
    rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
}

pub fn accent_rgb() -> [u8; 3] {
    let c = accent();
    [c.r(), c.g(), c.b()]
}

/// Change l'accent et réapplique le style (sélections, boutons actifs…).
pub fn set_accent(ctx: &egui::Context, c: [u8; 3]) {
    set_accent_value(c);
    apply_style(ctx);
}

/// Sans contexte (au démarrage, avant la fenêtre).
pub fn set_accent_value(c: [u8; 3]) {
    ACCENT_RGB.store(
        (c[0] as u32) << 16 | (c[1] as u32) << 8 | c[2] as u32,
        Ordering::Relaxed,
    );
}
pub const DANGER: Color32 = rgb(0xff, 0x4d, 0x4f);

pub const RADIUS: u8 = 6;

pub fn semibold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("semibold".into()))
}

pub fn body(size: f32) -> FontId {
    FontId::proportional(size)
}

pub fn mono(size: f32) -> FontId {
    FontId::monospace(size)
}

/// Charge Segoe UI / Cascadia Mono depuis Windows (sinon on garde les polices d'egui),
/// plus les icônes Phosphor.
fn fonts() -> FontDefinitions {
    let mut fonts = FontDefinitions::default();
    let dir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into());
    let load = |file: &str| std::fs::read(format!("{dir}\\Fonts\\{file}")).ok();

    let add = |fonts: &mut FontDefinitions, key: &str, file: &str, family: FontFamily| {
        if let Some(bytes) = load(file) {
            fonts
                .font_data
                .insert(key.into(), Arc::new(FontData::from_owned(bytes)));
            fonts
                .families
                .entry(family)
                .or_default()
                .insert(0, key.into());
            true
        } else {
            false
        }
    };

    add(&mut fonts, "segoe", "segoeui.ttf", FontFamily::Proportional);
    add(
        &mut fonts,
        "cascadia",
        "CascadiaMono.ttf",
        FontFamily::Monospace,
    );
    egui_phosphor::add_to_fonts(&mut fonts, egui_phosphor::Variant::Regular);

    // Famille "semibold" = Segoe UI Semibold, puis le reste (icônes comprises).
    let mut semi: Vec<String> = fonts.families[&FontFamily::Proportional].clone();
    if let Some(bytes) = load("seguisb.ttf") {
        fonts
            .font_data
            .insert("segoe-sb".into(), Arc::new(FontData::from_owned(bytes)));
        semi.insert(0, "segoe-sb".into());
    }
    fonts
        .families
        .insert(FontFamily::Name("semibold".into()), semi);
    fonts
}

pub fn install(ctx: &egui::Context) {
    ctx.set_fonts(fonts());
    apply_style(ctx);
}

fn apply_style(ctx: &egui::Context) {
    ctx.all_styles_mut(|style| {
        style.text_styles = [
            (TextStyle::Heading, semibold(19.0)),
            (TextStyle::Body, body(13.5)),
            (TextStyle::Button, body(13.5)),
            (TextStyle::Small, body(11.0)),
            (TextStyle::Monospace, mono(12.0)),
            (TextStyle::Name("value".into()), semibold(16.0)),
        ]
        .into();

        style.spacing.item_spacing = vec2(8.0, 8.0);
        style.spacing.button_padding = vec2(10.0, 6.0);
        style.spacing.interact_size = vec2(40.0, 28.0);
        style.spacing.slider_width = 130.0;
        // Fenêtres, menus et bulles d'aide : fondu à l'ouverture (celles de Windows décident).
        style.animation_time = if crate::motion::enabled() { 0.14 } else { 0.0 };

        let mut v = Visuals::dark();
        v.panel_fill = BG;
        v.window_fill = SURFACE_2;
        v.faint_bg_color = SURFACE;
        v.extreme_bg_color = rgb(0x09, 0x09, 0x0b);
        v.window_stroke = Stroke::new(1.0, BORDER_STRONG);
        v.window_corner_radius = CornerRadius::same(10);
        v.menu_corner_radius = CornerRadius::same(8);
        v.popup_shadow = Shadow {
            offset: [0, 8],
            blur: 24,
            spread: 0,
            color: Color32::from_black_alpha(140),
        };
        v.window_shadow = v.popup_shadow;
        v.selection.bg_fill = accent().gamma_multiply(0.35);
        v.selection.stroke = Stroke::new(1.0, accent());

        let r = CornerRadius::same(RADIUS);
        let w = &mut v.widgets;
        w.noninteractive.bg_fill = SURFACE;
        w.noninteractive.weak_bg_fill = SURFACE;
        w.noninteractive.bg_stroke = Stroke::new(1.0, BORDER);
        w.noninteractive.fg_stroke = Stroke::new(1.0, TEXT_MUTED);
        w.noninteractive.corner_radius = r;

        w.inactive.bg_fill = SURFACE_3;
        w.inactive.weak_bg_fill = SURFACE_2;
        w.inactive.bg_stroke = Stroke::new(1.0, BORDER);
        w.inactive.fg_stroke = Stroke::new(1.0, TEXT);
        w.inactive.corner_radius = r;

        w.hovered.bg_fill = BORDER_STRONG;
        w.hovered.weak_bg_fill = SURFACE_3;
        w.hovered.bg_stroke = Stroke::new(1.0, BORDER_STRONG);
        w.hovered.fg_stroke = Stroke::new(1.0, TEXT);
        w.hovered.corner_radius = r;
        w.hovered.expansion = 0.0;

        w.active.bg_fill = accent();
        w.active.weak_bg_fill = SURFACE_3;
        w.active.bg_stroke = Stroke::new(1.0, accent());
        w.active.fg_stroke = Stroke::new(1.0, TEXT);
        w.active.corner_radius = r;
        w.active.expansion = 0.0;

        w.open.weak_bg_fill = SURFACE_3;
        w.open.bg_stroke = Stroke::new(1.0, BORDER_STRONG);
        w.open.fg_stroke = Stroke::new(1.0, TEXT);
        w.open.corner_radius = r;

        style.visuals = v;
    });
}
