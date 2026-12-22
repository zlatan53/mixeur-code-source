//! Les animations de l'interface.
//!
//! - Elles ne touchent que l'affichage : la vraie valeur (volume, courbe…) change tout de suite.
//! - Elles ne redessinent que le temps qu'elles durent.
//! - Le réglage de Windows « Effets d'animation » les coupe toutes.

use std::fmt::Debug;
use std::hash::Hash;
use std::sync::LazyLock;

use eframe::egui::{Color32, Id, Response, Ui, emath::TSTransform, vec2};

static ON: LazyLock<bool> = LazyLock::new(|| {
    use windows::Win32::UI::WindowsAndMessaging::*;
    let mut on = windows::core::BOOL(1);
    let r = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some(&mut on as *mut _ as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    cfg!(test) || r.is_err() || on.as_bool()
});

pub fn enabled() -> bool {
    *ON
}

/// Part vite, arrive doucement.
pub fn ease(t: f32) -> f32 {
    1.0 - (1.0 - t.clamp(0.0, 1.0)).powi(3)
}

pub fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    if t <= 0.0 {
        a
    } else if t >= 1.0 {
        b
    } else {
        a.lerp_to_gamma(b, t)
    }
}

fn now(ui: &Ui) -> (f64, u64) {
    (ui.input(|i| i.time), ui.ctx().cumulative_frame_nr())
}

/// De 0 à 1 depuis que `id` est à l'écran. Repart s'il disparaît, ou si `key` change.
pub fn appear(ui: &Ui, id: impl Hash + Debug, key: impl Hash + Debug, secs: f32) -> f32 {
    if !enabled() {
        return 1.0;
    }
    let id = Id::NULL.with(("apparition", id));
    let key = Id::NULL.with(key);
    let (time, frame) = now(ui);
    let start = ui.data_mut(|d| {
        let start = match d.get_temp::<(Id, f64, u64)>(id) {
            Some((k, start, seen)) if k == key && seen + 1 >= frame => start,
            _ => time,
        };
        d.insert_temp(id, (key, start, frame));
        start
    });
    let t = (time - start) as f32 / secs;
    if t < 1.0 {
        ui.ctx().request_repaint();
    }
    ease(t)
}

/// La valeur à afficher : elle rejoint `target` en douceur quand celle-ci saute (préréglage,
/// double-clic, valeur tapée), et la suit exactement pendant qu'on la règle à la souris.
pub fn follow(ui: &Ui, id: impl Hash + Debug, target: f32, secs: f32) -> f32 {
    let id = Id::NULL.with(("suivi", id));
    let (time, frame) = now(ui);
    let live = !enabled() || ui.input(|i| i.pointer.any_down());
    let at = |from: f32, to: f32, start: f64| from + (to - from) * ease((time - start) as f32 / secs);
    let (from, start) = ui.data_mut(|d| {
        let (from, start) = match d.get_temp::<(f32, f32, f64, u64)>(id) {
            Some((from, to, start, seen)) if !live && seen + 1 >= frame => {
                if to == target {
                    (from, start)
                } else {
                    (at(from, to, start), time)
                }
            }
            _ => (target, time - secs as f64),
        };
        d.insert_temp(id, (from, target, start, frame));
        (from, start)
    });
    if from == target || time - start >= secs as f64 {
        return target;
    }
    ui.ctx().request_repaint();
    at(from, target, start)
}

/// Un état allumé / éteint, en fondu.
pub fn toward(ui: &Ui, id: impl Hash + Debug, on: bool) -> f32 {
    let secs = if enabled() { 0.14 } else { 0.0 };
    ui.ctx()
        .animate_bool_with_time(Id::NULL.with(("fondu", id)), on, secs)
}

pub fn hover(ui: &Ui, r: &Response) -> f32 {
    toward(ui, (r.id, "survol"), r.hovered() || r.dragged())
}

pub fn press(ui: &Ui, r: &Response) -> f32 {
    toward(ui, (r.id, "appui"), r.is_pointer_button_down_on())
}

/// Le contenu d'un onglet ou d'une étape : il arrive du côté où on va.
pub fn page<R>(ui: &mut Ui, id: &str, current: usize, add: impl FnOnce(&mut Ui) -> R) -> R {
    let away = (current as f32 - follow(ui, id, current as f32, 0.26)).clamp(-1.0, 1.0);
    if away == 0.0 {
        return add(ui);
    }
    ui.multiply_opacity(1.0 - away.abs());
    ui.with_visual_transform(TSTransform::from_translation(vec2(away * 28.0, 0.0)), add)
        .inner
}

/// Un cycle de 0 à 1 qui recommence. Ne demande pas d'image : il avance avec celles que
/// l'interface dessine déjà.
pub fn cycle(ui: &Ui, secs: f64) -> Option<f32> {
    enabled().then(|| ui.input(|i| i.time.rem_euclid(secs) / secs) as f32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{Context, Event, PointerButton, RawInput, pos2};

    /// Dessine une image à l'instant `time`.
    fn frame<R>(ctx: &Context, time: f64, events: Vec<Event>, mut f: impl FnMut(&Ui) -> R) -> R {
        let mut out = None;
        let input = RawInput {
            time: Some(time),
            events,
            ..Default::default()
        };
        ctx.run_ui(input, |ui| out = Some(f(ui))).textures_delta.clear();
        out.unwrap()
    }

    fn button(pressed: bool) -> Vec<Event> {
        vec![Event::PointerButton {
            pos: pos2(5.0, 5.0),
            button: PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        }]
    }

    #[test]
    fn values_glide_when_they_jump() {
        let ctx = Context::default();
        let show = |t, v| frame(&ctx, t, vec![], |ui| follow(ui, "x", v, 0.2));
        assert_eq!(show(0.0, 1.0), 1.0, "rien à rattraper au départ");
        assert_eq!(show(0.1, 5.0), 1.0, "le saut part de l'ancienne valeur");
        let mid = show(0.2, 5.0);
        assert!(mid > 1.5 && mid < 5.0, "{mid}");
        // Nouvelle cible en route : on repart de là où on est, sans saut.
        assert!((show(0.2, 0.0) - mid).abs() < 1e-3);
        assert_eq!(show(0.5, 0.0), 0.0);
    }

    #[test]
    fn values_stick_to_the_mouse() {
        let ctx = Context::default();
        let f = |v| move |ui: &Ui| follow(ui, "x", v, 0.2);
        frame(&ctx, 0.0, vec![], f(1.0));
        assert_eq!(frame(&ctx, 0.1, button(true), f(5.0)), 5.0);
        assert_eq!(frame(&ctx, 0.11, vec![], f(6.0)), 6.0);
        assert_eq!(frame(&ctx, 0.12, button(false), f(6.0)), 6.0);
    }

    #[test]
    fn appearing_restarts_after_an_absence() {
        let ctx = Context::default();
        let show = |t| frame(&ctx, t, vec![], |ui| appear(ui, "a", 0, 0.2));
        assert_eq!(show(0.0), 0.0);
        assert_eq!(show(0.3), 1.0);
        frame(&ctx, 0.4, vec![], |_| ());
        frame(&ctx, 0.5, vec![], |_| ());
        assert_eq!(show(0.6), 0.0);
    }
}
