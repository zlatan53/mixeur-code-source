//! L'icône de Mixeur dans la zone de notification (à côté de l'horloge).
//!
//! Un thread à part possède une petite fenêtre Windows invisible : c'est elle qui reçoit les
//! clics sur l'icône et les commandes du menu. Montrer / cacher la fenêtre principale se fait
//! directement en Win32 : quand elle est cachée, egui ne tourne plus, on ne peut pas passer par lui.
//!
//! Cette fenêtre sert aussi à l'instance unique : un deuxième Mixeur la retrouve par son nom
//! de classe et lui demande d'afficher le premier, puis se ferme.

use std::cell::{Cell, RefCell};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU8, Ordering};
use std::thread::JoinHandle;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFY_ICON_MESSAGE, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR, w};

use crate::lang::tr;
use crate::trf;
use crate::micfeed::PlayHandle;

/// Nom de classe de la fenêtre invisible (sert aussi à retrouver la première instance).
pub const CLASS: PCWSTR = w!("Mixeur.Tray");
/// Message de l'icône (clics).
const WM_TRAY: u32 = WM_APP + 1;
/// Message "affiche-toi" (envoyé par une deuxième instance).
pub const WM_SHOW: u32 = WM_APP + 2;
/// Message "affiche la bulle" (envoyé par l'interface la première fois qu'on cache).
const WM_BALLOON: u32 = WM_APP + 3;
/// Message "change de couleur" (wParam = 0xRRGGBB).
const WM_COLOR: u32 = WM_APP + 4;

/// Clic sur une notification de l'icône (NIN_BALLOONUSERCLICK).
const NIN_BALLOONUSERCLICK: u32 = WM_USER + 5;

const ID_OPEN: usize = 1;
const ID_STOP: usize = 2;
const ID_QUIT: usize = 3;

/// Quelle notification est affichée (pour savoir quoi faire si on clique dessus).
const BALLOON_INFO: u8 = 0;
const BALLOON_UPDATE: u8 = 1;

pub struct Tray {
    main: Arc<AtomicIsize>,
    quit: Arc<AtomicBool>,
    thread_id: u32,
    tray_hwnd: Arc<AtomicIsize>,
    thread: Option<JoinHandle<()>>,
    balloon_shown: bool,
    balloon_kind: Arc<AtomicU8>,
    update_clicked: Arc<AtomicBool>,
}

/// Ce dont le fil des mises à jour a besoin : savoir si la fenêtre est visible, et notifier.
/// (Shell_NotifyIcon marche depuis n'importe quel fil.)
#[derive(Clone)]
pub struct Notifier {
    main: Arc<AtomicIsize>,
    tray_hwnd: Arc<AtomicIsize>,
    balloon_kind: Arc<AtomicU8>,
}

impl Notifier {
    pub fn main_visible(&self) -> bool {
        main_visible(&self.main)
    }

    /// Notification Windows "mise à jour disponible" (un clic dessus ouvre Mixeur).
    pub fn notify_update(&self, version: &str) {
        let h = self.tray_hwnd.load(Ordering::Relaxed);
        if h == 0 {
            return;
        }
        self.balloon_kind.store(BALLOON_UPDATE, Ordering::Relaxed);
        if cfg!(debug_assertions) {
            eprintln!("[maj] notification Windows : Mixeur {version}");
        }
        notify(
            HWND(h as _),
            tr("Mise à jour de Mixeur disponible"),
            &trf!("Mixeur {} est prêt. Clique ici pour l'installer, ça prend quelques secondes.", version),
        );
    }
}

struct Ctx {
    main: Arc<AtomicIsize>,
    quit: Arc<AtomicBool>,
    player: PlayHandle,
    icon: Cell<HICON>,
    size: u32,
    taskbar_created: u32,
    balloon_kind: Arc<AtomicU8>,
    update_clicked: Arc<AtomicBool>,
}

thread_local! {
    static CTX: RefCell<Option<Ctx>> = const { RefCell::new(None) };
}

impl Tray {
    /// `main` : la fenêtre principale de Mixeur.
    pub fn start(main: isize, player: PlayHandle, color: [u8; 3]) -> Option<Tray> {
        let main = Arc::new(AtomicIsize::new(main));
        let quit = Arc::new(AtomicBool::new(false));
        let tray_hwnd = Arc::new(AtomicIsize::new(0));
        let balloon_kind = Arc::new(AtomicU8::new(BALLOON_INFO));
        let update_clicked = Arc::new(AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel();
        let shared = Shared {
            main: main.clone(),
            quit: quit.clone(),
            tray_hwnd: tray_hwnd.clone(),
            balloon_kind: balloon_kind.clone(),
            update_clicked: update_clicked.clone(),
        };
        let thread = std::thread::Builder::new()
            .name("tray".into())
            .spawn(move || run(shared, player, color, tx))
            .ok()?;
        let thread_id = rx.recv().ok()?;
        Some(Tray {
            main,
            quit,
            thread_id,
            tray_hwnd,
            thread: Some(thread),
            balloon_shown: false,
            balloon_kind,
            update_clicked,
        })
    }

    pub fn notifier(&self) -> Notifier {
        Notifier {
            main: self.main.clone(),
            tray_hwnd: self.tray_hwnd.clone(),
            balloon_kind: self.balloon_kind.clone(),
        }
    }

    /// On a cliqué sur la notification de mise à jour depuis la dernière fois.
    pub fn take_update_click(&self) -> bool {
        self.update_clicked.swap(false, Ordering::Relaxed)
    }

    /// "Quitter" a été choisi dans le menu de l'icône.
    pub fn quit_requested(&self) -> bool {
        self.quit.load(Ordering::Relaxed)
    }

    /// Redessine l'icône dans une nouvelle couleur.
    pub fn set_color(&self, c: [u8; 3]) {
        let h = self.tray_hwnd.load(Ordering::Relaxed);
        if h != 0 {
            let v = (c[0] as usize) << 16 | (c[1] as usize) << 8 | c[2] as usize;
            unsafe {
                let _ = PostMessageW(Some(HWND(h as _)), WM_COLOR, WPARAM(v), LPARAM(0));
            }
        }
    }

    /// La fenêtre principale est affichée (ni cachée dans l'icône, ni réduite).
    pub fn main_visible(&self) -> bool {
        main_visible(&self.main)
    }

    /// Cache la fenêtre sans bulle d'info (démarrage avec Windows).
    pub fn hide_quietly(&self) {
        unsafe {
            let _ = ShowWindow(HWND(self.main.load(Ordering::Relaxed) as _), SW_HIDE);
        }
    }

    /// Cache la fenêtre principale (Mixeur continue de tourner, l'icône reste).
    pub fn hide_main(&mut self) {
        unsafe {
            let _ = ShowWindow(HWND(self.main.load(Ordering::Relaxed) as _), SW_HIDE);
        }
        if !self.balloon_shown {
            self.balloon_shown = true;
            let h = self.tray_hwnd.load(Ordering::Relaxed);
            if h != 0 {
                unsafe {
                    let _ = PostMessageW(Some(HWND(h as _)), WM_BALLOON, WPARAM(0), LPARAM(0));
                }
            }
        }
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Demande au Mixeur en cours de quitter, et attend qu'il soit parti (8 s max). S'il y en a
/// plusieurs (les mises à jour jusqu'à la 0.1.3 pouvaient en lancer deux), tous sont fermés.
pub fn quit_existing() {
    unsafe {
        let mut asked = HWND::default();
        for _ in 0..80 {
            let Ok(h) = FindWindowW(CLASS, PCWSTR::null()) else {
                return;
            };
            if h != asked {
                let _ = PostMessageW(Some(h), WM_COMMAND, WPARAM(ID_QUIT), LPARAM(0));
                asked = h;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
}

/// Une deuxième instance demande à la première de s'afficher. `true` si elle existe.
pub fn activate_existing() -> bool {
    unsafe {
        let Ok(h) = FindWindowW(CLASS, PCWSTR::null()) else {
            return false;
        };
        // On est au premier plan (on vient d'être lancé) : on autorise l'autre à y passer.
        let mut pid = 0u32;
        GetWindowThreadProcessId(h, Some(&mut pid));
        let _ = AllowSetForegroundWindow(pid);
        let _ = PostMessageW(Some(h), WM_SHOW, WPARAM(0), LPARAM(0));
        true
    }
}

fn main_visible(main: &AtomicIsize) -> bool {
    let h = HWND(main.load(Ordering::Relaxed) as _);
    unsafe { IsWindowVisible(h).as_bool() && !IsIconic(h).as_bool() }
}

fn show_main(main: &AtomicIsize) {
    let h = HWND(main.load(Ordering::Relaxed) as _);
    unsafe {
        if IsIconic(h).as_bool() {
            let _ = ShowWindow(h, SW_RESTORE);
        } else {
            let _ = ShowWindow(h, SW_SHOW);
        }
        let _ = SetForegroundWindow(h);
    }
}

fn notify_data(hwnd: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        ..Default::default()
    }
}

fn copy_wide(dst: &mut [u16], s: &str) {
    for (d, c) in dst
        .iter_mut()
        .zip(s.encode_utf16().chain(std::iter::once(0)))
    {
        *d = c;
    }
}

fn add_icon(hwnd: HWND, icon: HICON) {
    set_icon(hwnd, icon, NIM_ADD);
}

fn set_icon(hwnd: HWND, icon: HICON, op: NOTIFY_ICON_MESSAGE) {
    let mut nid = notify_data(hwnd);
    nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY;
    nid.hIcon = icon;
    copy_wide(&mut nid.szTip, "Mixeur");
    unsafe {
        let _ = Shell_NotifyIconW(op, &nid);
    }
}

/// Notification Windows rattachée à l'icône (bulle sous Windows 10, toast sous Windows 11).
fn notify(hwnd: HWND, title: &str, text: &str) {
    let mut nid = notify_data(hwnd);
    nid.uFlags = NIF_INFO;
    nid.dwInfoFlags = NIIF_INFO;
    copy_wide(&mut nid.szInfoTitle, title);
    copy_wide(&mut nid.szInfo, text);
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
}

fn balloon(hwnd: HWND, kind: &AtomicU8) {
    kind.store(BALLOON_INFO, Ordering::Relaxed);
    notify(
        hwnd,
        tr("Mixeur tourne toujours"),
        tr("Ta soundboard et ses raccourcis restent actifs. Clique sur l'icône pour rouvrir Mixeur."),
    );
}

fn menu(hwnd: HWND) {
    unsafe {
        let Ok(m) = CreatePopupMenu() else { return };
        let _ = AppendMenuW(m, MF_STRING, ID_OPEN, &HSTRING::from(tr("Ouvrir Mixeur")));
        let _ = AppendMenuW(m, MF_STRING, ID_STOP, &HSTRING::from(tr("Arrêter les sons")));
        let _ = AppendMenuW(m, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(m, MF_STRING, ID_QUIT, &HSTRING::from(tr("Quitter Mixeur")));
        let _ = SetMenuDefaultItem(m, ID_OPEN as u32, 0);
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        // Sans ça, le menu ne se ferme pas quand on clique ailleurs (comportement Windows connu).
        let _ = SetForegroundWindow(hwnd);
        let _ = TrackPopupMenu(
            m,
            TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
            pt.x,
            pt.y,
            None,
            hwnd,
            None,
        );
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(m);
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let handled = CTX.with(|c| {
        let c = c.borrow();
        let ctx = c.as_ref()?;
        match msg {
            WM_TRAY => match (lp.0 as u32) & 0xFFFF {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => show_main(&ctx.main),
                WM_RBUTTONUP | WM_CONTEXTMENU => menu(hwnd),
                NIN_BALLOONUSERCLICK => {
                    if ctx.balloon_kind.load(Ordering::Relaxed) == BALLOON_UPDATE {
                        ctx.update_clicked.store(true, Ordering::Relaxed);
                    }
                    show_main(&ctx.main);
                }
                _ => {}
            },
            WM_SHOW => show_main(&ctx.main),
            WM_BALLOON => balloon(hwnd, &ctx.balloon_kind),
            WM_COLOR => {
                let v = wp.0;
                let c = [(v >> 16) as u8, (v >> 8) as u8, v as u8];
                if let Some(new) = make_icon(ctx.size, c) {
                    set_icon(hwnd, new, NIM_MODIFY);
                    let old = ctx.icon.replace(new);
                    if !old.is_invalid() {
                        unsafe {
                            let _ = DestroyIcon(old);
                        }
                    }
                }
            }
            WM_COMMAND => match wp.0 & 0xFFFF {
                ID_OPEN => show_main(&ctx.main),
                ID_STOP => ctx.player.stop_all(),
                ID_QUIT => {
                    // L'interface doit tourner pour sauvegarder et fermer : on l'affiche,
                    // puis on lui demande de se fermer (elle voit `quit` et ne se cache pas).
                    ctx.quit.store(true, Ordering::Relaxed);
                    show_main(&ctx.main);
                    let main = HWND(ctx.main.load(Ordering::Relaxed) as _);
                    unsafe {
                        let _ = PostMessageW(Some(main), WM_CLOSE, WPARAM(0), LPARAM(0));
                    }
                }
                _ => return None,
            },
            // L'Explorateur a redémarré : la barre des tâches a oublié les icônes.
            m if m == ctx.taskbar_created && m != 0 => add_icon(hwnd, ctx.icon.get()),
            _ => return None,
        }
        Some(LRESULT(0))
    });
    handled.unwrap_or_else(|| unsafe { DefWindowProcW(hwnd, msg, wp, lp) })
}

/// Ce que le fil de l'icône partage avec le reste de Mixeur.
struct Shared {
    main: Arc<AtomicIsize>,
    quit: Arc<AtomicBool>,
    tray_hwnd: Arc<AtomicIsize>,
    balloon_kind: Arc<AtomicU8>,
    update_clicked: Arc<AtomicBool>,
}

fn run(shared: Shared, player: PlayHandle, color: [u8; 3], ready: std::sync::mpsc::Sender<u32>) {
    let Shared {
        main,
        quit,
        tray_hwnd,
        balloon_kind,
        update_clicked,
    } = shared;
    unsafe {
        let Ok(module) = GetModuleHandleW(None) else {
            return;
        };
        let class = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: module.into(),
            lpszClassName: CLASS,
            ..Default::default()
        };
        RegisterClassW(&class);
        // Fenêtre jamais affichée (outil, hors barre des tâches) : une vraie fenêtre plutôt
        // qu'une fenêtre "message seul", pour que le menu se ferme bien et qu'on la retrouve.
        let Ok(hwnd) = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            CLASS,
            w!("Mixeur"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(module.into()),
            None,
        ) else {
            return;
        };
        tray_hwnd.store(hwnd.0 as isize, Ordering::Relaxed);
        let size = GetSystemMetrics(SM_CXSMICON).max(16) as u32;
        let icon = make_icon(size, color).unwrap_or_default();
        CTX.with(|c| {
            *c.borrow_mut() = Some(Ctx {
                main,
                quit,
                player,
                icon: Cell::new(icon),
                size,
                taskbar_created: RegisterWindowMessageW(w!("TaskbarCreated")),
                balloon_kind,
                update_clicked,
            })
        });
        add_icon(hwnd, icon);
        let _ = ready.send(GetCurrentThreadId());

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        let _ = Shell_NotifyIconW(NIM_DELETE, &notify_data(hwnd));
        let _ = DestroyWindow(hwnd);
        let icon = CTX.with(|c| c.borrow().as_ref().map(|x| x.icon.get()));
        if let Some(icon) = icon.filter(|i| !i.is_invalid()) {
            let _ = DestroyIcon(icon);
        }
    }
}

fn make_icon(size: u32, color: [u8; 3]) -> Option<HICON> {
    let rgba = crate::logo::logo_rgba(size, color);
    // Windows veut du BGRA (prémultiplié n'est pas nécessaire avec CreateIcon 32 bits).
    let mut bgra = rgba.clone();
    for px in bgra.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    let mask = vec![0u8; (size.div_ceil(32) * 4 * size) as usize];
    unsafe {
        CreateIcon(
            None,
            size as i32,
            size as i32,
            1,
            32,
            mask.as_ptr(),
            bgra.as_ptr(),
        )
        .ok()
    }
}
