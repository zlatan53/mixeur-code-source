// Pas de fenêtre console derrière l'appli en mode release.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod appeq;
mod appvol;
mod config;
mod dsp;
mod engine;
mod filepick;
mod hotkeys;
mod install;
mod logo;
mod lang;
mod loopback;
mod micfeed;
mod micmute;
mod motion;
mod overlay;
mod presets;
mod setup_ui;
mod soundboard;
mod startup;
mod studio;
mod system;
mod theme;
mod titlebar;
mod tray;
mod ui;
mod update;
mod widgets;

use std::sync::Arc;

use eframe::egui;

/// Un seul Mixeur à la fois : s'il tourne déjà (caché dans l'icône), on l'affiche et on s'arrête.
fn already_running() -> bool {
    // (Debug : les captures d'écran lancent un deuxième Mixeur à côté du tien.)
    if cfg!(debug_assertions) && std::env::var_os("MIXEUR_PAGE").is_some() {
        return false;
    }
    !claim_instance(windows::core::w!("Local\\Mixeur.Instance"), tray::activate_existing)
}

/// Prend la place de "seul Mixeur" (`true`), ou réveille celui qui l'a déjà (`false`).
///
/// Celui qui a la place peut ne pas encore répondre (il démarre, son icône n'existe pas) ou être
/// en train de se fermer (mise à jour) : on attend de savoir lequel des deux, au lieu de se
/// lancer à côté de lui.
fn claim_instance(name: windows::core::PCWSTR, wake: impl Fn() -> bool) -> bool {
    use windows::Win32::Foundation::{WAIT_ABANDONED, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{CreateMutexW, WaitForSingleObject};
    unsafe {
        // Le mutex vit jusqu'à la fin du processus (jamais fermé exprès).
        let Ok(mutex) = CreateMutexW(None, false, name) else {
            return true;
        };
        for _ in 0..80 {
            let got = WaitForSingleObject(mutex, 100);
            if got == WAIT_OBJECT_0 || got == WAIT_ABANDONED {
                return true;
            }
            if wake() {
                return false;
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::claim_instance;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::time::Duration;
    use windows::core::w;

    /// Deux Mixeur lancés au même instant : un seul reste, même si le premier met du temps à
    /// pouvoir répondre.
    #[test]
    fn only_one_instance_survives_a_simultaneous_start() {
        static READY: AtomicBool = AtomicBool::new(false);
        let winners = AtomicU32::new(0);
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    let name = w!("Local\\Mixeur.Test.Simultaneous");
                    if claim_instance(name, || READY.load(Ordering::SeqCst)) {
                        winners.fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(600));
                        READY.store(true, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(600));
                    }
                });
            }
        });
        assert_eq!(winners.load(Ordering::SeqCst), 1);
    }

    /// L'ancien Mixeur se ferme sans répondre (mise à jour) : le nouveau prend sa place.
    #[test]
    fn takes_over_when_the_previous_one_exits() {
        let claim = || claim_instance(w!("Local\\Mixeur.Test.TakeOver"), || false);
        std::thread::scope(|s| {
            s.spawn(|| {
                assert!(claim());
                std::thread::sleep(Duration::from_millis(500));
            });
            std::thread::sleep(Duration::from_millis(100));
            assert!(claim());
        });
    }
}

fn main() -> eframe::Result {
    // Mode admin (lancé via UAC par l'interface) : installe/retire l'APO puis quitte.
    let args: Vec<String> = std::env::args().collect();
    if let Some(code) = system::run_admin_command(&args) {
        std::process::exit(code);
    }
    // La langue, avant la première fenêtre (et le raccourci créé par l'installation).
    let config = config::load();
    lang::set(config.as_ref().and_then(|c| c.lang.as_deref()));
    if let Some(code) = startup::run_cli(&args) {
        std::process::exit(code);
    }
    if let Some(code) = install::run_cli(&args) {
        std::process::exit(code);
    }
    // Les fenêtres d'installation et de désinstallation (pas besoin de l'instance unique).
    match args.get(1).map(String::as_str) {
        Some("--setup") => {
            let update = args.iter().any(|a| a == "--update");
            let title = if update {
                lang::tr("Mise à jour de Mixeur")
            } else {
                lang::tr("Installation de Mixeur")
            };
            return setup_ui::run(title, [660.0, 500.0], move || {
                Box::new(setup_ui::SetupApp::new(update))
            });
        }
        Some("--uninstall") => {
            return setup_ui::run(lang::tr("Désinstaller Mixeur"), [620.0, 500.0], || {
                Box::new(setup_ui::UninstallApp::new())
            });
        }
        _ => {}
    }
    if already_running() {
        return Ok(());
    }
    startup::maintain();
    // La couleur d'accent choisie, dès la première image (fenêtre, icône).
    let accent = config
        .and_then(|c| c.accent)
        .unwrap_or(theme::PALETTE[0].1);
    theme::set_accent_value(accent);
    // Lancé par Windows au démarrage : directement dans la zone de notification.
    let hidden = args.iter().any(|a| a == startup::MINIMIZED_ARG);

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Mixeur")
            .with_inner_size([1280.0, 780.0])
            .with_min_inner_size([980.0, 560.0])
            .with_visible(!hidden)
            .with_icon(Arc::new(egui::IconData {
                rgba: logo::logo_rgba(64, accent),
                width: 64,
                height: 64,
            })),
        ..Default::default()
    };
    eframe::run_native(
        "Mixeur",
        options,
        Box::new(|cc| Ok(Box::new(ui::MixerApp::new(cc)))),
    )
}
