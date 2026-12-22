//! MixeurSetup.exe : le fichier unique à lancer (ou à donner) pour installer Mixeur.
//!
//! Il contient mixeur.exe et mixeur_apo.dll. Il les dépose dans un dossier temporaire puis
//! lance `mixeur.exe --setup` : l'assistant d'installation (fenêtres au style de Mixeur) fait
//! le reste, et efface ce dossier temporaire à la fin.
//!
//! (Option de test : `--target <dossier>` dépose les fichiers là, sans lancer l'assistant.)

#![windows_subsystem = "windows"]

use std::path::PathBuf;
use std::process::Command;

use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
use windows::core::HSTRING;

static EXE: &[u8] = include_bytes!(env!("MIXEUR_PAYLOAD_EXE"));
static DLL: &[u8] = include_bytes!(env!("MIXEUR_PAYLOAD_DLL"));

fn error(text: &str) {
    unsafe {
        MessageBoxW(
            None,
            &HSTRING::from(text),
            &HSTRING::from("Installation de Mixeur"),
            MB_OK | MB_ICONERROR,
        );
    }
}

fn main() {
    if EXE.is_empty() || DLL.is_empty() {
        error(
            "Cet installateur est incomplet : il a été compilé sans Mixeur. \
             Utilise build-installer.ps1 pour le fabriquer.",
        );
        return;
    }
    let args: Vec<String> = std::env::args().collect();
    let test_target = args
        .iter()
        .position(|a| a == "--target")
        .and_then(|i| args.get(i + 1))
        .map(PathBuf::from);
    let dir = test_target.clone().unwrap_or_else(|| {
        std::env::temp_dir().join(format!("MixeurSetup-{}", std::process::id()))
    });

    let res = std::fs::create_dir_all(&dir)
        .and_then(|_| std::fs::write(dir.join("mixeur.exe"), EXE))
        .and_then(|_| std::fs::write(dir.join("mixeur_apo.dll"), DLL));
    if let Err(e) = res {
        error(&format!(
            "Impossible de préparer l'installation dans {} :\n{e}",
            dir.display()
        ));
        std::process::exit(1);
    }
    let mut wizard = Command::new(dir.join("mixeur.exe"));
    wizard.arg("--setup");
    // Lancé par Mixeur lui-même pour se mettre à jour : pas de questions.
    if args.iter().any(|a| a == "--update") {
        wizard.arg("--update");
    }
    if test_target.is_none()
        && let Err(e) = wizard.spawn()
    {
        error(&format!(
            "Impossible de lancer l'assistant d'installation :\n{e}"
        ));
        std::process::exit(1);
    }
}
