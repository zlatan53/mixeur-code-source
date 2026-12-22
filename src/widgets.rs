//! Widgets dessinés à la main : fader, vumètres, interrupteur, boutons-icônes…

use eframe::egui::{
    self, Align2, Color32, CursorIcon, Rect, Response, Sense, Stroke, StrokeKind, Ui, pos2, vec2,
};

use crate::lang::tr;
use crate::motion::{self, mix};
use crate::theme::*;

pub const FADER_MIN_DB: f32 = -60.0;
pub const FADER_MAX_DB: f32 = 12.0;
pub const METER_MIN_DB: f32 = -60.0;
pub const METER_MAX_DB: f32 = 6.0;

/// Petit titre de section en capitales.
pub fn section_label(ui: &mut Ui, text: &str) {
    ui.label(
        egui::RichText::new(text.to_uppercase())
            .font(semibold(10.5))
            .color(TEXT_FAINT),
    );
}

/// Bouton carré avec une icône Phosphor. `active` = état allumé (fond accent).
pub fn icon_button(ui: &mut Ui, icon: &str, active: bool, tooltip: &str) -> Response {
    turning_button(ui, icon, active, tooltip, 0.0)
}

/// Le même, dont l'icône tourne de `turn` radians quand il s'allume (l'engrenage).
pub fn turning_button(
    ui: &mut Ui,
    icon: &str,
    active: bool,
    tooltip: &str,
    turn: f32,
) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(30.0, 30.0), Sense::click());
    let resp = resp
        .on_hover_text(tooltip)
        .on_hover_cursor(CursorIcon::PointingHand);
    let on = motion::toward(ui, (resp.id, "actif"), active);
    let (rect, (fill, stroke, fg)) = button_look(ui, &resp, rect, on, (accent(), accent(), BG));
    let angle = motion::follow(ui, (resp.id, "tour"), if active { turn } else { 0.0 }, 0.3);
    let p = ui.painter();
    p.rect(
        rect,
        RADIUS,
        fill,
        Stroke::new(1.0, stroke),
        StrokeKind::Inside,
    );
    let glyph = p.layout_no_wrap(icon.into(), body(16.0), fg);
    p.add(
        egui::epaint::TextShape::new(rect.center() - glyph.size() / 2.0, glyph, fg)
            .with_angle_and_anchor(angle, Align2::CENTER_CENTER),
    );
    resp
}

type Look = (Color32, Color32, Color32);

/// L'aspect d'un bouton (cadre, puis fond, bord, texte) entre repos, survol et allumé, en fondu.
/// Il s'enfonce un peu sous le clic.
fn button_look(ui: &Ui, resp: &Response, rect: Rect, on: f32, lit: Look) -> (Rect, Look) {
    let h = motion::hover(ui, resp);
    let off = (
        mix(SURFACE_2, SURFACE_3, h),
        mix(BORDER, BORDER_STRONG, h),
        mix(TEXT_MUTED, TEXT, h),
    );
    (
        rect.shrink(motion::press(ui, resp)),
        (
            mix(off.0, lit.0, on),
            mix(off.1, lit.1, on),
            mix(off.2, lit.2, on),
        ),
    )
}

/// Bouton principal avec icône + texte. `filled` = fond accent.
pub fn primary_button(ui: &mut Ui, icon: &str, label: &str, filled: bool) -> Response {
    let galley = ui
        .painter()
        .layout_no_wrap(label.into(), semibold(13.0), TEXT);
    let (rect, resp) = ui.allocate_exact_size(vec2(galley.size().x + 50.0, 32.0), Sense::click());
    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    let h = motion::hover(ui, &resp);
    let rect = rect.shrink(motion::press(ui, &resp));
    let p = ui.painter();
    let (fill, stroke, fg) = if filled {
        (mix(accent(), accent().gamma_multiply(0.88), h), accent(), BG)
    } else {
        (mix(SURFACE_2, SURFACE_3, h), BORDER_STRONG, TEXT)
    };
    p.rect(
        rect,
        RADIUS,
        fill,
        Stroke::new(1.0, stroke),
        StrokeKind::Inside,
    );
    p.text(
        pos2(rect.left() + 14.0, rect.center().y),
        Align2::LEFT_CENTER,
        icon,
        body(15.0),
        fg,
    );
    p.galley(
        pos2(rect.left() + 36.0, rect.center().y - galley.size().y / 2.0),
        galley,
        fg,
    );
    resp
}

/// Petit bouton de routage (A1, A2, B1…), allumé = accent.
pub fn route_chip(ui: &mut Ui, label: &str, on: bool, tooltip: &str) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(40.0, 26.0), Sense::click());
    let resp = resp
        .on_hover_text(tooltip)
        .on_hover_cursor(CursorIcon::PointingHand);
    let on = motion::toward(ui, (resp.id, "actif"), on);
    let (rect, (fill, stroke, fg)) = button_look(ui, &resp, rect, on, (accent(), accent(), BG));
    let p = ui.painter();
    p.rect(
        rect,
        RADIUS,
        fill,
        Stroke::new(1.0, stroke),
        StrokeKind::Inside,
    );
    p.text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        semibold(12.0),
        fg,
    );
    resp
}

/// Étiquette fixe (nom de bus dans l'en-tête d'une tranche).
pub fn tag(ui: &mut Ui, label: &str) {
    let galley = ui
        .painter()
        .layout_no_wrap(label.into(), semibold(11.0), TEXT_MUTED);
    let (rect, _) = ui.allocate_exact_size(galley.size() + vec2(12.0, 6.0), Sense::hover());
    let p = ui.painter();
    p.rect(
        rect,
        4.0,
        SURFACE_3,
        Stroke::new(1.0, BORDER_STRONG),
        StrokeKind::Inside,
    );
    p.galley(rect.min + vec2(6.0, 3.0), galley, TEXT_MUTED);
}

/// Encadré d'information (ou d'avertissement) avec une icône.
pub fn notice(ui: &mut Ui, icon: &str, color: Color32, text: &str) {
    let shown = motion::appear(ui, ("avis", text), (), 0.25);
    let (color, text_color) = (color.gamma_multiply(shown), TEXT.gamma_multiply(shown));
    egui::Frame::new()
        .fill(color.gamma_multiply(0.07))
        .stroke(Stroke::new(1.0, color.gamma_multiply(0.28)))
        .corner_radius(RADIUS)
        .inner_margin(egui::Margin::symmetric(12, 9))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_top(|ui| {
                ui.label(egui::RichText::new(icon).size(15.0).color(color));
                ui.add(egui::Label::new(egui::RichText::new(text).color(text_color)).wrap());
            });
        });
}

/// Interrupteur on/off.
pub fn switch(ui: &mut Ui, on: &mut bool) -> Response {
    let (rect, mut resp) = ui.allocate_exact_size(vec2(32.0, 18.0), Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    let t = motion::toward(ui, (resp.id, "actif"), *on);
    let p = ui.painter();
    let track = mix(SURFACE_3, accent(), t);
    p.rect(
        rect,
        9.0,
        track,
        Stroke::new(1.0, mix(BORDER_STRONG, accent(), t)),
        StrokeKind::Inside,
    );
    let x = egui::lerp((rect.left() + 9.0)..=(rect.right() - 9.0), t);
    p.circle_filled(
        pos2(x, rect.center().y),
        6.0,
        mix(TEXT_MUTED, BG, t),
    );
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

/// Pastille de statut ("Actif" / "Arrêté").
pub fn status_chip(ui: &mut Ui, running: bool) {
    let (label, color) = if running {
        (tr("Actif"), accent())
    } else {
        (tr("Arrêté"), TEXT_FAINT)
    };
    let galley = ui
        .painter()
        .layout_no_wrap(label.into(), semibold(11.0), color);
    let size = vec2(galley.size().x + 26.0, 22.0);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let p = ui.painter();
    p.rect(
        rect,
        11.0,
        color.gamma_multiply(0.10),
        Stroke::new(1.0, color.gamma_multiply(0.35)),
        StrokeKind::Inside,
    );
    p.circle_filled(pos2(rect.left() + 11.0, rect.center().y), 3.0, color);
    p.galley(
        pos2(rect.left() + 19.0, rect.center().y - galley.size().y / 2.0),
        galley,
        color,
    );
}

fn fader_t(db: f32) -> f32 {
    // Courbe "audio" : plus de précision autour de 0 dB qu'en bas de course.
    ((db - FADER_MIN_DB) / (FADER_MAX_DB - FADER_MIN_DB))
        .clamp(0.0, 1.0)
        .powf(1.6)
}

fn fader_db(t: f32) -> f32 {
    FADER_MIN_DB + t.clamp(0.0, 1.0).powf(1.0 / 1.6) * (FADER_MAX_DB - FADER_MIN_DB)
}

/// Fader vertical avec graduations. Double-clic = 0 dB.
pub fn fader(ui: &mut Ui, gain_db: &mut f32, height: f32) -> Response {
    let (rect, mut resp) = ui.allocate_exact_size(vec2(52.0, height), Sense::click_and_drag());
    let track_x = rect.right() - 14.0;
    let top = rect.top() + 8.0;
    let bottom = rect.bottom() - 8.0;
    let y_of = |db: f32| bottom - fader_t(db) * (bottom - top);

    if let Some(pos) = resp.interact_pointer_pos() {
        if resp.dragged() || resp.clicked() {
            let t = (bottom - pos.y) / (bottom - top);
            *gain_db = (fader_db(t) * 10.0).round() / 10.0;
            resp.mark_changed();
        }
    }
    if resp.double_clicked() {
        *gain_db = 0.0;
        resp.mark_changed();
    }

    let shown = motion::follow(ui, (resp.id, "valeur"), fader_t(*gain_db), 0.22);
    let h = motion::hover(ui, &resp);
    let p = ui.painter();
    for db in [12.0, 6.0, 0.0, -6.0, -12.0, -24.0, -40.0, -60.0] {
        let y = y_of(db);
        let label = if db == FADER_MIN_DB {
            "-∞".to_string()
        } else if db > 0.0 {
            format!("+{db}")
        } else {
            format!("{db}")
        };
        let color = if db == 0.0 { TEXT_MUTED } else { TEXT_FAINT };
        p.text(
            pos2(track_x - 14.0, y),
            Align2::RIGHT_CENTER,
            label,
            body(10.0),
            color,
        );
        p.line_segment(
            [pos2(track_x - 10.0, y), pos2(track_x - 6.0, y)],
            Stroke::new(1.0, color),
        );
    }
    let track = Rect::from_min_max(pos2(track_x - 2.0, top), pos2(track_x + 2.0, bottom));
    p.rect_filled(track, 2.0, SURFACE_3);
    let cap_y = bottom - shown * (bottom - top);
    p.rect_filled(
        Rect::from_min_max(pos2(track_x - 2.0, cap_y), pos2(track_x + 2.0, bottom)),
        2.0,
        BORDER_STRONG,
    );

    let cap = Rect::from_center_size(pos2(track_x, cap_y), vec2(22.0, 12.0));
    p.rect(
        cap,
        3.0,
        mix(rgb_gray(0xd8), TEXT, h),
        Stroke::new(1.0, BG),
        StrokeKind::Outside,
    );
    p.line_segment(
        [
            pos2(cap.left() + 5.0, cap_y),
            pos2(cap.right() - 5.0, cap_y),
        ],
        Stroke::new(1.0, BG),
    );

    resp.on_hover_cursor(CursorIcon::ResizeVertical)
}

fn rgb_gray(v: u8) -> Color32 {
    Color32::from_gray(v)
}

/// Vumètre stéréo vertical, monochrome, qui vire à l'accent près de la saturation.
pub fn meter(ui: &mut Ui, levels_db: [f32; 2], height: f32) {
    let (rect, resp) = ui.allocate_exact_size(vec2(14.0, height), Sense::hover());
    let held = hold_peaks(ui, resp.id, levels_db);
    let p = ui.painter();
    let top = rect.top() + 8.0;
    let bottom = rect.bottom() - 8.0;
    // Même échelle que le fader : les graduations tombent en face.
    let y_of = |db: f32| bottom - fader_t(db) * (bottom - top);
    for (ch, &level) in levels_db.iter().enumerate() {
        let x0 = rect.left() + ch as f32 * 8.0;
        let col = Rect::from_min_max(pos2(x0, top), pos2(x0 + 5.0, bottom));
        p.rect_filled(col, 1.0, SURFACE_3);
        let zones = [
            (METER_MIN_DB, -9.0, rgb_gray(0xc8)),
            (-9.0, -1.0, accent()),
            (-1.0, METER_MAX_DB, DANGER),
        ];
        for (lo, hi, color) in zones {
            if level > lo {
                let r = Rect::from_min_max(
                    pos2(col.left(), y_of(level.min(hi))),
                    pos2(col.right(), y_of(lo)),
                );
                p.rect_filled(r, 1.0, color);
            }
        }
        // Le repère de crête, tant que le niveau est redescendu en dessous.
        let peak = held[ch];
        if peak > level + 0.5
            && let Some((_, _, color)) = zones.iter().rev().find(|z| peak > z.0)
        {
            let y = y_of(peak);
            let r = Rect::from_min_max(pos2(col.left(), y), pos2(col.right(), y + 1.5));
            p.rect_filled(r, 0.0, *color);
        }
    }
}

/// Garde la crête une seconde à l'écran, puis la laisse redescendre.
fn hold_peaks(ui: &Ui, id: egui::Id, levels: [f32; 2]) -> [f32; 2] {
    let (now, dt) = ui.input(|i| (i.time, i.stable_dt.min(0.1)));
    let id = id.with("crete");
    let mut held = ui
        .data(|d| d.get_temp::<[(f32, f64); 2]>(id))
        .unwrap_or([(METER_MIN_DB, now); 2]);
    for (h, level) in held.iter_mut().zip(levels) {
        if level >= h.0 {
            *h = (level, now);
        } else if now - h.1 > 1.0 {
            h.0 = (h.0 - 30.0 * dt).max(level);
        }
    }
    ui.data_mut(|d| d.insert_temp(id, held));
    held.map(|h| h.0)
}

/// Accepte "2.5k", "2,5 kHz", "+3 dB", "250"…
fn parse_number(s: &str) -> Option<f64> {
    let lower = s.to_lowercase().replace(',', ".");
    let num: String = lower
        .chars()
        .filter(|c| c.is_ascii_digit() || matches!(c, '.' | '-'))
        .collect();
    let v: f64 = num.parse().ok()?;
    Some(if lower.contains('k') { v * 1000.0 } else { v })
}

pub fn format_freq(f: f32) -> String {
    if f >= 1000.0 {
        // "2.5 kHz", "10 kHz", "1.25 kHz" : pas de zéros inutiles.
        let s = format!("{:.2}", f / 1000.0);
        let s = s.trim_end_matches('0').trim_end_matches('.');
        format!("{s} kHz")
    } else {
        format!("{f:.0} Hz")
    }
}

/// Onglets en pilule : (icône, texte). Retourne `true` si l'onglet a changé.
pub fn tabs(ui: &mut Ui, current: &mut usize, items: &[(&str, &str)]) -> bool {
    let font = semibold(13.0);
    let widths: Vec<f32> = items
        .iter()
        .map(|(_, l)| {
            ui.painter()
                .layout_no_wrap((*l).into(), font.clone(), TEXT)
                .size()
                .x
                + 46.0
        })
        .collect();
    let total = widths.iter().sum::<f32>() + 8.0;
    let (rect, _) = ui.allocate_exact_size(vec2(total, 36.0), Sense::hover());
    let p = ui.painter().clone();
    p.rect(
        rect,
        RADIUS + 2,
        SURFACE_2,
        Stroke::new(1.0, BORDER),
        StrokeKind::Inside,
    );
    // La pastille glisse jusqu'à l'onglet choisi.
    let id = ui.scope_id().with("onglets");
    let before: f32 = widths[..(*current).min(widths.len())].iter().sum();
    let left = motion::follow(ui, (id, "x"), before, 0.24);
    let width = motion::follow(ui, (id, "w"), widths.get(*current).copied().unwrap_or(0.0), 0.24);
    if width > 0.0 {
        p.rect(
            Rect::from_min_size(
                rect.min + vec2(4.0 + left, 4.0),
                vec2(width, rect.height() - 8.0),
            ),
            RADIUS,
            SURFACE_3,
            Stroke::new(1.0, BORDER_STRONG),
            StrokeKind::Inside,
        );
    }
    let mut x = rect.left() + 4.0;
    let mut changed = false;
    for (i, ((ic, label), w)) in items.iter().zip(widths).enumerate() {
        let cell = Rect::from_min_size(pos2(x, rect.top() + 4.0), vec2(w, rect.height() - 8.0));
        x += w;
        let resp = ui
            .interact(cell, ui.scope_id().with(("tab", i)), Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand);
        let sel = *current == i;
        if resp.clicked() && !sel {
            *current = i;
            changed = true;
        }
        let h = motion::hover(ui, &resp);
        let s = motion::toward(ui, (resp.id, "actif"), sel);
        p.rect_filled(cell, RADIUS, SURFACE_3.gamma_multiply(0.5 * h * (1.0 - s)));
        let fg = mix(TEXT_MUTED, TEXT, h.max(s));
        p.text(
            pos2(cell.left() + 13.0, cell.center().y),
            Align2::LEFT_CENTER,
            *ic,
            body(15.0),
            mix(fg, accent(), s),
        );
        p.text(
            pos2(cell.left() + 34.0, cell.center().y),
            Align2::LEFT_CENTER,
            *label,
            font.clone(),
            fg,
        );
    }
    changed
}

/// Curseur horizontal maison : titre et valeur au-dessus, piste fine, poignée ronde.
/// Double-clic : valeur par défaut. Si la plage passe par zéro, la piste part de zéro.
pub fn slider(
    ui: &mut Ui,
    label: &str,
    value: &mut f32,
    range: std::ops::RangeInclusive<f32>,
    default: f32,
    format: impl Fn(f32) -> String,
) -> Response {
    let w = ui.available_width();
    let enabled = ui.is_enabled();
    ui.horizontal(|ui| {
        ui.set_width(w);
        ui.label(egui::RichText::new(label).size(12.5).color(TEXT_MUTED));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(
                egui::RichText::new(format(*value))
                    .font(mono(12.0))
                    .color(if enabled { TEXT } else { TEXT_FAINT }),
            );
        });
    });
    let (rect, mut resp) = ui.allocate_exact_size(vec2(w, 18.0), Sense::click_and_drag());
    resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    let (lo, hi) = (*range.start(), *range.end());
    let track = rect.shrink2(vec2(7.0, 0.0));
    if (resp.dragged() || resp.clicked())
        && let Some(pos) = resp.interact_pointer_pos()
    {
        let t = ((pos.x - track.left()) / track.width()).clamp(0.0, 1.0);
        let v = lo + t * (hi - lo);
        if v != *value {
            *value = v;
            resp.mark_changed();
        }
    }
    if resp.double_clicked() {
        *value = default;
        resp.mark_changed();
    }
    let to_x = |v: f32| track.left() + ((v - lo) / (hi - lo)).clamp(0.0, 1.0) * track.width();
    let y = rect.center().y;
    let kx = to_x(motion::follow(ui, (resp.id, "valeur"), *value, 0.22));
    let h = motion::hover(ui, &resp);
    let p = ui.painter();
    p.rect_filled(
        Rect::from_min_max(pos2(track.left(), y - 2.0), pos2(track.right(), y + 2.0)),
        2.0,
        SURFACE_3,
    );
    let from = if lo < 0.0 && hi > 0.0 {
        to_x(0.0)
    } else {
        track.left()
    };
    let accent = if enabled { accent() } else { TEXT_FAINT };
    p.rect_filled(
        Rect::from_min_max(pos2(from.min(kx), y - 2.0), pos2(from.max(kx), y + 2.0)),
        2.0,
        accent,
    );
    let r = 6.5 + 1.5 * h;
    p.circle(
        pos2(kx, y),
        r,
        if enabled { TEXT } else { TEXT_MUTED },
        Stroke::new(2.0, BG),
    );
    resp
}

/// Petit bouton texte arrondi (préréglages, modes). `on` = allumé.
pub fn chip(ui: &mut Ui, label: &str, on: bool) -> Response {
    let galley = ui
        .painter()
        .layout_no_wrap(label.into(), semibold(12.0), TEXT);
    let (rect, resp) = ui.allocate_exact_size(vec2(galley.size().x + 22.0, 28.0), Sense::click());
    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    let on = motion::toward(ui, (resp.id, "actif"), on);
    let lit = (accent().gamma_multiply(0.16), accent(), accent());
    let (rect, (fill, stroke, fg)) = button_look(ui, &resp, rect, on, lit);
    let p = ui.painter();
    p.rect(
        rect,
        14.0,
        fill,
        Stroke::new(1.0, stroke),
        StrokeKind::Inside,
    );
    p.text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        semibold(12.0),
        fg,
    );
    resp
}

/// Vumètre horizontal fin (0..1 linéaire → échelle en dB).
pub fn hmeter(ui: &mut Ui, level: f32, width: f32) {
    let (rect, _) = ui.allocate_exact_size(vec2(width, 6.0), Sense::hover());
    let db = 20.0 * level.max(1e-6).log10();
    let t = ((db - METER_MIN_DB) / (0.0 - METER_MIN_DB)).clamp(0.0, 1.0);
    let p = ui.painter();
    p.rect_filled(rect, 3.0, SURFACE_3);
    if t > 0.0 {
        let fill = Rect::from_min_size(rect.min, vec2(rect.width() * t, rect.height()));
        p.rect_filled(fill, 3.0, if db > -1.0 { DANGER } else { accent() });
    }
}

/// Nombre modifiable, discret : glisser pour régler, **clic pour taper la valeur**.
/// Accepte "2.5k", "-6", "+3 dB", "250 Hz"… Fond visible seulement au survol.
pub fn num_field(
    ui: &mut Ui,
    value: &mut f32,
    range: std::ops::RangeInclusive<f32>,
    speed: f32,
    width: f32,
    format: impl Fn(f32) -> String + 'static,
) -> Response {
    ui.scope(|ui| {
        let v = &mut ui.style_mut().visuals.widgets;
        v.inactive.weak_bg_fill = SURFACE_2;
        v.inactive.bg_stroke = Stroke::new(1.0, BORDER);
        v.hovered.weak_bg_fill = SURFACE_3;
        v.hovered.bg_stroke = Stroke::new(1.0, BORDER_STRONG);
        v.active.weak_bg_fill = SURFACE_3;
        v.active.bg_stroke = Stroke::new(1.0, accent());
        ui.style_mut().drag_value_text_style = egui::TextStyle::Monospace;
        let dv = egui::DragValue::new(value)
            .range(range)
            .speed(speed)
            .custom_formatter(move |v, _| format(v as f32))
            .custom_parser(parse_number)
            .update_while_editing(false);
        ui.add_sized(vec2(width, 24.0), dv)
            .on_hover_text(tr("Glisser pour régler · clic pour taper une valeur"))
    })
    .inner
}

/// Curseur vertical bipolaire (la barre part de 0). Double-clic : valeur par défaut.
pub fn vslider(
    ui: &mut Ui,
    value: &mut f32,
    range: std::ops::RangeInclusive<f32>,
    default: f32,
    height: f32,
) -> Response {
    let (rect, mut resp) = ui.allocate_exact_size(vec2(36.0, height), Sense::click_and_drag());
    resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    let (lo, hi) = (*range.start(), *range.end());
    let track = rect.shrink2(vec2(0.0, 8.0));
    if (resp.dragged() || resp.clicked())
        && let Some(pos) = resp.interact_pointer_pos()
    {
        let t = ((track.bottom() - pos.y) / track.height()).clamp(0.0, 1.0);
        let v = ((lo + t * (hi - lo)) * 2.0).round() / 2.0; // pas de 0,5
        if v != *value {
            *value = v;
            resp.mark_changed();
        }
    }
    if resp.double_clicked() {
        *value = default;
        resp.mark_changed();
    }
    let enabled = ui.is_enabled();
    let to_y = |v: f32| track.bottom() - ((v - lo) / (hi - lo)).clamp(0.0, 1.0) * track.height();
    let x = rect.center().x;
    let ky = to_y(motion::follow(ui, (resp.id, "valeur"), *value, 0.25));
    let h = motion::hover(ui, &resp);
    let p = ui.painter();
    p.rect_filled(
        Rect::from_min_max(pos2(x - 2.0, track.top()), pos2(x + 2.0, track.bottom())),
        2.0,
        SURFACE_3,
    );
    // Graduation du zéro.
    let zy = to_y(0.0_f32.clamp(lo, hi));
    p.line_segment(
        [pos2(x - 9.0, zy), pos2(x + 9.0, zy)],
        Stroke::new(1.0, BORDER_STRONG),
    );
    p.rect_filled(
        Rect::from_min_max(pos2(x - 2.0, zy.min(ky)), pos2(x + 2.0, zy.max(ky))),
        2.0,
        if enabled { accent() } else { TEXT_FAINT },
    );
    let r = 7.5 + 1.5 * h;
    p.circle(
        pos2(x, ky),
        r,
        if enabled { TEXT } else { TEXT_MUTED },
        Stroke::new(2.0, BG),
    );
    resp
}

/// Petit interrupteur texte discret : allumé = texte accent sur fond léger, sans aplat criard.
pub fn soft_toggle(ui: &mut Ui, label: &str, on: bool, tooltip: &str) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(40.0, 30.0), Sense::click());
    let resp = resp
        .on_hover_text(tooltip)
        .on_hover_cursor(CursorIcon::PointingHand);
    let on = motion::toward(ui, (resp.id, "actif"), on);
    let lit = (
        accent().gamma_multiply(0.12),
        accent().gamma_multiply(0.5),
        accent(),
    );
    let (rect, (fill, stroke, fg)) = button_look(ui, &resp, rect, on, lit);
    let p = ui.painter();
    p.rect(
        rect,
        RADIUS,
        fill,
        Stroke::new(1.0, stroke),
        StrokeKind::Inside,
    );
    p.text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        semibold(11.5),
        fg,
    );
    resp
}

/// Pastille de couleur (choix de l'accent). Sélectionnée : anneau clair + coche.
pub fn swatch(ui: &mut Ui, rgb: [u8; 3], selected: bool) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(32.0, 32.0), Sense::click());
    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    let c = Color32::from_rgb(rgb[0], rgb[1], rgb[2]);
    let s = motion::toward(ui, (resp.id, "actif"), selected);
    let h = motion::hover(ui, &resp);
    let p = ui.painter();
    let center = rect.center();
    let ring = mix(BORDER_STRONG.gamma_multiply(h), TEXT, s);
    p.circle_stroke(center, 12.0 + 3.0 * h.max(s), Stroke::new(1.5 + 0.5 * s, ring));
    p.circle_filled(center, 12.0 - s, c);
    if s > 0.0 {
        p.text(
            center,
            Align2::CENTER_CENTER,
            egui_phosphor::regular::CHECK,
            body(13.0),
            BG.gamma_multiply(s),
        );
    }
    resp
}
