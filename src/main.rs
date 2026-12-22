// Pas de fenêtre console derrière l'appli en mode release.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod config;
mod dsp;
mod engine;
mod filepick;
mod hotkeys;
mod install;
mod logo;
mod loopback;
mod micfeed;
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
    use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
    use windows::Win32::System::Threading::CreateMutexW;
    use windows::core::w;
    // (Debug : les captures d'écran lancent un deuxième Mixeur à côté du tien.)
    if cfg!(debug_assertions) && std::env::var_os("MIXEUR_PAGE").is_some() {
        return false;
    }
    unsafe {
        // Le mutex vit jusqu'à la fin du processus (jamais fermé exprès).
        let _mutex = CreateMutexW(None, true, w!("Local\\Mixeur.Instance"));
        GetLastError() == ERROR_ALREADY_EXISTS && tray::activate_existing()
    }
}

fn main() -> eframe::Result {
    // Mode admin (lancé via UAC par l'interface) : installe/retire l'APO puis quitte.
    let args: Vec<String> = std::env::args().collect();
    if let Some(code) = system::run_admin_command(&args) {
        std::process::exit(code);
    }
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
                "Mise à jour de Mixeur"
            } else {
                "Installation de Mixeur"
            };
            return setup_ui::run(title, [660.0, 500.0], move || {
                Box::new(setup_ui::SetupApp::new(update))
            });
        }
        Some("--uninstall") => {
            return setup_ui::run("Désinstaller Mixeur", [620.0, 500.0], || {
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
    let accent = config::load()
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
