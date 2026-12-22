//! Raccourcis clavier globaux (soundboard, couper le micro) : ils marchent même quand Mixeur est en
//! arrière-plan ou réduit (en pleine partie, dans Discord…).
//!
//! Windows envoie `WM_HOTKEY` au thread qui a appelé `RegisterHotKey` : on a donc un thread
//! dédié avec sa boucle de messages. C'est **lui** qui agit (via `PlayHandle` et `MicSwitch`) :
//! quand Mixeur est réduit, l'interface ne se redessine plus, on ne peut pas compter sur elle.

use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use eframe::egui;
use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, RegisterHotKey,
    UnregisterHotKey,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetMessageW, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW, WM_APP, WM_HOTKEY, WM_QUIT,
    WM_USER,
};

use crate::lang::tr;
use crate::micfeed::PlayHandle;
use crate::micmute::MicSwitch;
use crate::soundboard::Clip;

// ───────────────────────── combinaison ─────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hotkey {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    /// Code de touche virtuelle Windows (VK_…).
    pub vk: u32,
}

const VK_F1: u32 = 0x70;

impl Hotkey {
    pub fn ctrl_shift(vk: u32) -> Hotkey {
        Hotkey {
            ctrl: true,
            alt: false,
            shift: true,
            vk,
        }
    }

    fn modifiers(&self) -> HOT_KEY_MODIFIERS {
        let mut m = MOD_NOREPEAT;
        if self.ctrl {
            m |= MOD_CONTROL;
        }
        if self.alt {
            m |= MOD_ALT;
        }
        if self.shift {
            m |= MOD_SHIFT;
        }
        m
    }

    pub fn label(&self) -> String {
        let mut s = String::new();
        for (on, name) in [
            (self.ctrl, tr("Ctrl+")),
            (self.alt, "Alt+"),
            (self.shift, tr("Maj+")),
        ] {
            if on {
                s.push_str(name);
            }
        }
        s + &key_name(self.vk)
    }

    /// Depuis une touche pressée dans Mixeur. Sans modificateur, seules les touches F
    /// sont acceptées : un raccourci global sur "A" t'empêcherait d'écrire des "a" partout.
    pub fn from_event(
        key: egui::Key,
        physical: Option<egui::Key>,
        m: egui::Modifiers,
    ) -> Option<Hotkey> {
        // Chiffres : la position physique (sur AZERTY, la touche "1" produit "&").
        // Lettres : la touche logique (sur AZERTY, la position QWERTY "A" est la touche "Q").
        let k = match physical {
            Some(p) if vk_of(p).is_some_and(|v| (0x30..=0x39).contains(&v)) => p,
            _ => key,
        };
        let vk = vk_of(k)?;
        let is_f = (VK_F1..VK_F1 + 24).contains(&vk);
        if !(m.ctrl || m.alt || m.shift || is_f) {
            return None;
        }
        Some(Hotkey {
            ctrl: m.ctrl,
            alt: m.alt,
            shift: m.shift,
            vk,
        })
    }
}

fn vk_of(k: egui::Key) -> Option<u32> {
    use egui::Key::*;
    let digits = [Num0, Num1, Num2, Num3, Num4, Num5, Num6, Num7, Num8, Num9];
    if let Some(i) = digits.iter().position(|d| *d == k) {
        return Some(0x30 + i as u32);
    }
    let letters = [
        A, B, C, D, E, F, G, H, I, J, K, L, M, N, O, P, Q, R, S, T, U, V, W, X, Y, Z,
    ];
    if let Some(i) = letters.iter().position(|d| *d == k) {
        return Some(0x41 + i as u32);
    }
    let fkeys = [
        F1, F2, F3, F4, F5, F6, F7, F8, F9, F10, F11, F12, F13, F14, F15, F16, F17, F18, F19, F20,
        F21, F22, F23, F24,
    ];
    if let Some(i) = fkeys.iter().position(|d| *d == k) {
        return Some(VK_F1 + i as u32);
    }
    Some(match k {
        Space => 0x20,
        PageUp => 0x21,
        PageDown => 0x22,
        End => 0x23,
        Home => 0x24,
        ArrowLeft => 0x25,
        ArrowUp => 0x26,
        ArrowRight => 0x27,
        ArrowDown => 0x28,
        Insert => 0x2D,
        Delete => 0x2E,
        _ => return None,
    })
}

fn key_name(vk: u32) -> String {
    match vk {
        0x30..=0x39 | 0x41..=0x5A => char::from_u32(vk).unwrap_or('?').to_string(),
        v if (VK_F1..VK_F1 + 24).contains(&v) => format!("F{}", v - VK_F1 + 1),
        0x20 => tr("Espace").into(),
        0x21 => tr("PgPréc").into(),
        0x22 => tr("PgSuiv").into(),
        0x23 => tr("Fin").into(),
        0x24 => tr("Début").into(),
        0x25 => "←".into(),
        0x26 => "↑".into(),
        0x27 => "→".into(),
        0x28 => "↓".into(),
        0x2D => tr("Inser").into(),
        0x2E => tr("Suppr").into(),
        v => format!("#{v:02X}"),
    }
}

// ───────────────────────── le thread ─────────────────────────

#[derive(Clone)]
pub enum Action {
    Play { sound: u64, clip: Clip, volume: f32 },
    StopAll,
    ToggleMic,
}

#[derive(Clone)]
pub struct Binding {
    pub hotkey: Hotkey,
    pub action: Action,
}

#[derive(Default)]
struct Table {
    /// Identifiant Windows du raccourci (= position + 1) → action.
    bindings: Vec<(i32, Binding)>,
    /// Raccourcis refusés par Windows (déjà pris par une autre appli).
    failed: Vec<Hotkey>,
}

pub struct Hotkeys {
    table: Arc<Mutex<Table>>,
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
    /// Actions déclenchées depuis le clavier (pour l'affichage).
    pub fired: mpsc::Receiver<Action>,
    registered: Vec<Hotkey>,
}

impl Hotkeys {
    pub fn start(ctx: egui::Context, player: PlayHandle, mic: MicSwitch) -> Option<Hotkeys> {
        let table = Arc::new(Mutex::new(Table::default()));
        let (fired_tx, fired) = mpsc::channel();
        let (id_tx, id_rx) = mpsc::channel();
        let t = table.clone();
        let thread = std::thread::Builder::new()
            .name("hotkeys".into())
            .spawn(move || run(t, player, mic, fired_tx, ctx, id_tx))
            .ok()?;
        let thread_id = id_rx.recv().ok()?;
        Some(Hotkeys {
            table,
            thread_id,
            thread: Some(thread),
            fired,
            registered: Vec::new(),
        })
    }

    /// Met à jour les raccourcis. Ne réenregistre auprès de Windows que si les combinaisons
    /// ont changé (le son ou le volume d'un raccourci, eux, changent sans rien redemander).
    pub fn set(&mut self, list: Vec<Binding>) {
        let keys: Vec<Hotkey> = list.iter().map(|b| b.hotkey).collect();
        if let Ok(mut t) = self.table.lock() {
            t.bindings = list
                .into_iter()
                .enumerate()
                .map(|(i, b)| (i as i32 + 1, b))
                .collect();
        }
        if keys != self.registered {
            self.registered = keys;
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_APP, WPARAM(0), LPARAM(0));
            }
        }
    }

    /// Raccourcis que Windows a refusés (déjà utilisés ailleurs).
    pub fn failed(&self) -> Vec<Hotkey> {
        self.table
            .lock()
            .map(|t| t.failed.clone())
            .unwrap_or_default()
    }
}

impl Drop for Hotkeys {
    fn drop(&mut self) {
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn run(
    table: Arc<Mutex<Table>>,
    player: PlayHandle,
    mic: MicSwitch,
    fired: mpsc::Sender<Action>,
    ctx: egui::Context,
    id_tx: mpsc::Sender<u32>,
) {
    let mut msg = MSG::default();
    let mut active: Vec<i32> = Vec::new();
    unsafe {
        // Crée la file de messages du thread avant d'annoncer son identifiant.
        let _ = PeekMessageW(&mut msg, None, WM_USER, WM_USER, PM_NOREMOVE);
        let _ = id_tx.send(GetCurrentThreadId());
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            match msg.message {
                WM_HOTKEY => {
                    let id = msg.wParam.0 as i32;
                    let action = table.lock().ok().and_then(|t| {
                        t.bindings
                            .iter()
                            .find(|(i, _)| *i == id)
                            .map(|(_, b)| b.action.clone())
                    });
                    if let Some(a) = action {
                        match &a {
                            Action::Play {
                                sound,
                                clip,
                                volume,
                            } => player.play(*sound, clip, *volume),
                            Action::StopAll => player.stop_all(),
                            Action::ToggleMic => mic.toggle(),
                        }
                        let _ = fired.send(a);
                        ctx.request_repaint();
                    }
                }
                WM_APP => {
                    for id in active.drain(..) {
                        let _ = UnregisterHotKey(None, id);
                    }
                    let Ok(mut t) = table.lock() else { continue };
                    let mut failed = Vec::new();
                    for (id, b) in &t.bindings {
                        match RegisterHotKey(None, *id, b.hotkey.modifiers(), b.hotkey.vk) {
                            Ok(()) => active.push(*id),
                            Err(_) => failed.push(b.hotkey),
                        }
                    }
                    t.failed = failed;
                    drop(t);
                    ctx.request_repaint();
                }
                _ => {}
            }
        }
        for id in active {
            let _ = UnregisterHotKey(None, id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::micfeed::PlayHandle;

    #[test]
    fn labels_and_rules() {
        let m = egui::Modifiers {
            ctrl: true,
            shift: true,
            ..Default::default()
        };
        let hk = Hotkey::from_event(egui::Key::Num1, Some(egui::Key::Num1), m).unwrap();
        assert_eq!(hk.label(), "Ctrl+Maj+1");
        // Une lettre seule est refusée, une touche F seule acceptée.
        let none = egui::Modifiers::default();
        assert!(Hotkey::from_event(egui::Key::A, None, none).is_none());
        assert_eq!(
            Hotkey::from_event(egui::Key::F13, None, none)
                .unwrap()
                .label(),
            "F13"
        );
    }

    /// Vrai raccourci global : enregistre Ctrl+Alt+Maj+F24 et le simule au clavier.
    /// `cargo test -p mixeur global_hotkey -- --ignored`
    #[test]
    #[ignore]
    fn global_hotkey_fires() {
        use windows::Win32::UI::Input::KeyboardAndMouse::*;
        let (handle, _a, _b) = PlayHandle::detached();
        let mut hk = Hotkeys::start(egui::Context::default(), handle, MicSwitch::new(false)).unwrap();
        let combo = Hotkey {
            ctrl: true,
            alt: true,
            shift: true,
            vk: VK_F24.0 as u32,
        };
        hk.set(vec![Binding {
            hotkey: combo,
            action: Action::StopAll,
        }]);
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(hk.failed().is_empty(), "refusé par Windows");
        let key = |vk: VIRTUAL_KEY, up: bool| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    dwFlags: if up {
                        KEYEVENTF_KEYUP
                    } else {
                        KEYBD_EVENT_FLAGS(0)
                    },
                    ..Default::default()
                },
            },
        };
        let f24 = VIRTUAL_KEY(VK_F24.0);
        let seq = [
            key(VK_CONTROL, false),
            key(VK_MENU, false),
            key(VK_SHIFT, false),
            key(f24, false),
            key(f24, true),
            key(VK_SHIFT, true),
            key(VK_MENU, true),
            key(VK_CONTROL, true),
        ];
        unsafe { SendInput(&seq, size_of::<INPUT>() as i32) };
        let got = hk.fired.recv_timeout(std::time::Duration::from_secs(2));
        assert!(matches!(got, Ok(Action::StopAll)), "raccourci non reçu");
    }
}
