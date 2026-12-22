//! Lancer Mixeur au démarrage de Windows (sans admin : clé "Run" de ton compte).
//! Il démarre caché, directement dans la zone de notification (`--minimized`).
//!
//! Comme une appli normale (Discord, Spotify…), Mixeur s'installe d'abord dans
//! `%LOCALAPPDATA%\Programs\Mixeur`, et c'est cette copie installée qui s'inscrit au
//! démarrage. Un programme non signé qui s'inscrit au démarrage depuis un dossier
//! temporaire, c'est le comportement typique d'un malware : Windows Defender le bloque
//! (`Behavior:Win32/Persistence.A!ml`).

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::lang::tr;
use crate::trf;

use winreg::RegKey;
use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_WRITE};

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const VALUE: &str = "Mixeur";
pub const MINIMIZED_ARG: &str = "--minimized";
/// `mixeur.exe --autostart on|off` : (dés)inscrit la copie installée, puis quitte.
const AUTOSTART_ARG: &str = "--autostart";

/// L'entrée de Mixeur dans Paramètres → Applications installées.
pub const UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\Mixeur";

/// Dossier proposé par défaut : `%LOCALAPPDATA%\Programs\Mixeur`.
pub fn default_install_dir() -> Option<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")?;
    Some(PathBuf::from(base).join("Programs").join("Mixeur"))
}

/// Là où Mixeur est installé : le dossier choisi dans l'installateur (retenu dans son entrée
/// "Applications installées"), sinon le dossier par défaut.
pub fn install_dir() -> Option<PathBuf> {
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags(UNINSTALL_KEY, KEY_READ)
        .and_then(|k| k.get_value::<String, _>("InstallLocation"))
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(default_install_dir)
}

/// Inscrit l'exécutable en cours au démarrage de Windows (appelé par la copie installée).
pub fn register_current() -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    run_key(true)?.set_value(VALUE, &command_for(&exe))
}

fn installed_exe() -> Option<PathBuf> {
    Some(install_dir()?.join("mixeur.exe"))
}

fn same_path(a: &Path, b: &Path) -> bool {
    a.to_string_lossy()
        .eq_ignore_ascii_case(&b.to_string_lossy())
}

/// On est la copie installée.
fn is_installed_copy() -> bool {
    match (std::env::current_exe(), installed_exe()) {
        (Ok(cur), Some(inst)) => same_path(&cur, &inst),
        _ => false,
    }
}

fn command_for(exe: &Path) -> String {
    format!("\"{}\" {MINIMIZED_ARG}", exe.display())
}

fn run_key(write: bool) -> std::io::Result<RegKey> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    if write {
        hkcu.create_subkey(RUN_KEY)
            .map(|(k, _)| k)
            .and_then(|_| hkcu.open_subkey_with_flags(RUN_KEY, KEY_READ | KEY_WRITE))
    } else {
        hkcu.open_subkey_with_flags(RUN_KEY, KEY_READ)
    }
}

fn run_value() -> Option<String> {
    run_key(false).ok()?.get_value::<String, _>(VALUE).ok()
}

/// Activé, et pointe bien vers la copie installée.
pub fn is_enabled() -> bool {
    match (run_value(), installed_exe()) {
        (Some(v), Some(exe)) => v == command_for(&exe),
        _ => false,
    }
}

/// Copie `mixeur.exe` et `mixeur_apo.dll` dans le dossier d'installation s'ils ont changé.
/// Retourne `true` si quelque chose a été copié.
pub fn sync_install() -> std::io::Result<bool> {
    let cur = std::env::current_exe()?;
    let dir = install_dir().ok_or_else(|| std::io::Error::other(tr("LOCALAPPDATA introuvable")))?;
    if is_installed_copy() {
        return Ok(false);
    }
    std::fs::create_dir_all(&dir)?;
    let mut copied = false;
    let src_dir = cur.parent().unwrap_or(Path::new("."));
    for name in ["mixeur.exe", "mixeur_apo.dll"] {
        let src = if name == "mixeur.exe" {
            cur.clone()
        } else {
            src_dir.join(name)
        };
        let dst = dir.join(name);
        let Ok(new) = std::fs::read(&src) else {
            continue;
        };
        if std::fs::read(&dst).ok().as_deref() != Some(&new[..]) {
            std::fs::write(&dst, &new)?;
            copied = true;
        }
    }
    Ok(copied)
}

/// Installe (copie) puis demande à la copie installée de s'inscrire au démarrage.
pub fn enable() -> Result<(), String> {
    sync_install().map_err(|e| trf!("copie dans {} impossible : {}", format_args!("{:?}", install_dir()), e))?;
    let exe = installed_exe().ok_or(tr("LOCALAPPDATA introuvable"))?;
    let st = Command::new(&exe)
        .args([AUTOSTART_ARG, "on"])
        .status()
        .map_err(|e| trf!("lancement de {} impossible : {}", exe.display(), e))?;
    if st.success() && is_enabled() {
        Ok(())
    } else {
        Err(tr("l'inscription au démarrage a échoué").into())
    }
}

pub fn disable() -> std::io::Result<()> {
    match run_key(true)?.delete_value(VALUE) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        r => r,
    }
}

/// Au lancement : si le démarrage auto est actif, garde la copie installée à jour
/// (chaque `cargo run --release` la remplace), et retire une ancienne inscription qui
/// pointait vers le dossier de compilation (celle que Defender bloquait).
pub fn maintain() {
    std::thread::spawn(crate::install::clean_old_payloads);
    if let Some(v) = run_value() {
        let temp = std::env::temp_dir().to_string_lossy().to_lowercase();
        if v.to_lowercase().contains(&temp) {
            let _ = disable();
        }
    }
    // (Pas en debug : on ne remplace pas la version installée par une version de test.)
    if is_enabled() && !cfg!(debug_assertions) {
        let _ = sync_install();
    }
}

/// Mode ligne de commande (`--autostart on|off`) : appelé par `enable` sur la copie installée.
pub fn run_cli(args: &[String]) -> Option<i32> {
    let i = args.iter().position(|a| a == AUTOSTART_ARG)?;
    let on = args.get(i + 1).is_some_and(|v| v == "on");
    let res = if on {
        // Seule la copie installée s'inscrit (jamais un exécutable du dossier de compilation).
        if !is_installed_copy() {
            return Some(1);
        }
        match (std::env::current_exe(), run_key(true)) {
            (Ok(exe), Ok(key)) => key.set_value(VALUE, &command_for(&exe)),
            (Err(e), _) | (_, Err(e)) => Err(e),
        }
    } else {
        disable()
    };
    Some(if res.is_ok() { 0 } else { 1 })
}
