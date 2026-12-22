//! Barre de titre maison (comme Discord) : la barre du haut de Mixeur remplace celle de Windows,
//! avec nos propres boutons réduire / agrandir / fermer, et le bouton de mise à jour à côté.
//!
//! On ne passe pas la fenêtre "sans bordure" : on garde le cadre de Windows (ombre, coins
//! arrondis, redimensionnement, ancrage sur les bords de l'écran, animations) et on retire
//! seulement la bande de titre, en interceptant deux messages de la fenêtre :
//! - WM_NCCALCSIZE : la zone dessinée par Mixeur monte jusqu'en haut de la fenêtre ;
//! - WM_NCHITTEST  : on dit à Windows quelles zones de notre barre servent à déplacer la
//!   fenêtre (double-clic pour agrandir, glisser vers le haut de l'écran, clic droit = menu
//!   système : tout reste celui de Windows).

use std::sync::Mutex;
use std::sync::atomic::{AtomicI32, AtomicIsize, Ordering};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::*;

static HWND_MAIN: AtomicIsize = AtomicIsize::new(0);
/// Hauteur de la barre, en pixels de la fenêtre.
static CAPTION_H: AtomicI32 = AtomicI32::new(0);
/// Zones cliquables de la barre (onglets, boutons) : là, pas de déplacement de fenêtre.
static NO_DRAG: Mutex<Vec<[i32; 4]>> = Mutex::new(Vec::new());

/// À appeler une fois, sur le fil de la fenêtre.
pub fn install(hwnd: isize) {
    let h = HWND(hwnd as _);
    unsafe {
        if SetWindowSubclass(h, Some(subclass), 1, 0).as_bool() {
            HWND_MAIN.store(hwnd, Ordering::Relaxed);
            // Windows recalcule le cadre tout de suite (sinon : à la prochaine taille).
            let _ = SetWindowPos(
                h,
                None,
                0,
                0,
                0,
                0,
                SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }
}

/// La barre maison est en place (sinon on garde l'interface d'avant, sans nos boutons).
pub fn active() -> bool {
    HWND_MAIN.load(Ordering::Relaxed) != 0
}

/// À chaque image : hauteur de la barre et zones cliquables, en pixels de la fenêtre.
pub fn set_zones(caption_h: i32, no_drag: Vec<[i32; 4]>) {
    CAPTION_H.store(caption_h, Ordering::Relaxed);
    if let Ok(mut z) = NO_DRAG.lock() {
        *z = no_drag;
    }
}

fn hwnd() -> HWND {
    HWND(HWND_MAIN.load(Ordering::Relaxed) as _)
}

pub fn is_maximized() -> bool {
    active() && unsafe { IsZoomed(hwnd()).as_bool() }
}

pub fn minimize() {
    unsafe {
        let _ = ShowWindow(hwnd(), SW_MINIMIZE);
    }
}

pub fn toggle_maximize() {
    let cmd = if is_maximized() { SW_RESTORE } else { SW_MAXIMIZE };
    unsafe {
        let _ = ShowWindow(hwnd(), cmd);
    }
}

/// Épaisseur du cadre de redimensionnement (dépend de l'échelle d'affichage).
fn frame_thickness(h: HWND) -> i32 {
    unsafe {
        let dpi = GetDpiForWindow(h);
        GetSystemMetricsForDpi(SM_CYFRAME, dpi) + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi)
    }
}

unsafe extern "system" fn subclass(
    h: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    unsafe {
        match msg {
            WM_NCCALCSIZE if wp.0 != 0 => {
                let p = lp.0 as *mut NCCALCSIZE_PARAMS;
                let top = (*p).rgrc[0].top;
                // Windows calcule le cadre habituel (bords gauche, droit, bas)…
                let r = DefSubclassProc(h, msg, wp, lp);
                // …puis on rend le haut à Mixeur. Agrandie, la fenêtre déborde de l'écran de
                // l'épaisseur du cadre : on la compense pour ne pas couper le haut de la barre.
                (*p).rgrc[0].top = top + if IsZoomed(h).as_bool() { frame_thickness(h) } else { 0 };
                r
            }
            WM_NCHITTEST => {
                let r = DefSubclassProc(h, msg, wp, lp);
                if r.0 as u32 != HTCLIENT {
                    return r; // bords gauche / droit / bas : Windows s'en occupe
                }
                let mut pt = POINT {
                    x: (lp.0 & 0xFFFF) as i16 as i32,
                    y: ((lp.0 >> 16) & 0xFFFF) as i16 as i32,
                };
                let _ = ScreenToClient(h, &mut pt);
                if !IsZoomed(h).as_bool() && pt.y < frame_thickness(h) {
                    return LRESULT(HTTOP as isize);
                }
                if pt.y < CAPTION_H.load(Ordering::Relaxed) {
                    let clickable = NO_DRAG.lock().is_ok_and(|z| {
                        z.iter()
                            .any(|r| pt.x >= r[0] && pt.y >= r[1] && pt.x < r[2] && pt.y < r[3])
                    });
                    if !clickable {
                        return LRESULT(HTCAPTION as isize);
                    }
                }
                r
            }
            _ => DefSubclassProc(h, msg, wp, lp),
        }
    }
}
