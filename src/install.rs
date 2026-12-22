//! Installation "maison" (sans outil externe), pour ton compte uniquement, sans admin.
//!
//!  - `MixeurSetup.exe` dépose Mixeur dans un dossier temporaire et lance `mixeur.exe --setup` :
//!    l'assistant (fenêtres de `setup_ui.rs`) copie Mixeur dans le dossier choisi, puis lance
//!    la copie installée avec `--install-finish [--desktop] [--start-menu] [--autostart]` :
//!    raccourcis, démarrage auto et entrée dans Paramètres → Applications installées ;
//!  - "Désinstaller" (dans les Paramètres de Windows) lance `mixeur.exe --uninstall`, qui ouvre
//!    la fenêtre de désinstallation.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoTaskMemFree, IPersistFile,
};
use windows::Win32::UI::Shell::{
    FOLDERID_Desktop, FOLDERID_Programs, IShellLinkW, KF_FLAG_DEFAULT, SHGetKnownFolderPath,
    ShellLink,
};
use windows::core::{HSTRING, Interface};
use winreg::RegKey;
use winreg::enums::HKEY_CURRENT_USER;

use crate::lang::tr;
use crate::trf;
use crate::startup::{self, UNINSTALL_KEY};
use crate::{system, tray};

/// Ce que l'utilisateur a coché dans l'assistant.
#[derive(Clone, Copy)]
pub struct Options {
    pub desktop: bool,
    pub start_menu: bool,
    pub autostart: bool,
}

/// `--install-finish …` (appelé sur la copie installée). `None` si ce n'est pas ce mode.
pub fn run_cli(args: &[String]) -> Option<i32> {
    if args.get(1).map(String::as_str) != Some("--install-finish") {
        return None;
    }
    let has = |f: &str| args.iter().any(|a| a == f);
    Some(finish(Options {
        desktop: has("--desktop"),
        start_menu: has("--start-menu"),
        autostart: has("--autostart"),
    }))
}

pub fn known_folder(id: &windows::core::GUID) -> Option<PathBuf> {
    unsafe {
        let p = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as _));
        s.map(PathBuf::from)
    }
}

fn start_menu_shortcut() -> Option<PathBuf> {
    Some(known_folder(&FOLDERID_Programs)?.join("Mixeur.lnk"))
}

fn desktop_shortcut() -> Option<PathBuf> {
    Some(known_folder(&FOLDERID_Desktop)?.join("Mixeur.lnk"))
}

/// Crée un raccourci `.lnk` (API Windows, comme l'Explorateur).
fn make_shortcut(lnk: &Path, target: &Path) -> windows::core::Result<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(&HSTRING::from(target.as_os_str()))?;
        if let Some(dir) = target.parent() {
            link.SetWorkingDirectory(&HSTRING::from(dir.as_os_str()))?;
        }
        link.SetDescription(&HSTRING::from(
            tr("Mixeur : égaliseur, effets de voix, soundboard"),
        ))?;
        link.SetIconLocation(&HSTRING::from(target.as_os_str()), 0)?;
        link.cast::<IPersistFile>()?
            .Save(&HSTRING::from(lnk.as_os_str()), true)
    }
}

fn dir_size_kb(dir: &Path) -> u32 {
    std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| e.metadata().ok())
                .map(|m| m.len())
                .sum::<u64>()
        })
        .map(|b| (b / 1024) as u32)
        .unwrap_or(0)
}

/// Sur la copie installée : entrée "Applications installées", raccourcis, démarrage auto.
fn finish(opts: Options) -> i32 {
    let Ok(exe) = std::env::current_exe() else {
        return 1;
    };
    let dir = exe.parent().unwrap_or(Path::new(".")).to_path_buf();
    let res: std::io::Result<()> = (|| {
        let (key, _) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(UNINSTALL_KEY)?;
        key.set_value("DisplayName", &"Mixeur")?;
        key.set_value("DisplayVersion", &env!("CARGO_PKG_VERSION"))?;
        key.set_value("Publisher", &"Mixeur")?;
        key.set_value("DisplayIcon", &exe.display().to_string())?;
        key.set_value("InstallLocation", &dir.display().to_string())?;
        key.set_value(
            "UninstallString",
            &format!("\"{}\" --uninstall", exe.display()),
        )?;
        key.set_value("NoModify", &1u32)?;
        key.set_value("NoRepair", &1u32)?;
        key.set_value("EstimatedSize", &dir_size_kb(&dir))?;
        Ok(())
    })();
    // Raccourcis : on crée ceux qui sont cochés et on retire les autres (réinstallation).
    for (want, lnk) in [
        (opts.start_menu, start_menu_shortcut()),
        (opts.desktop, desktop_shortcut()),
    ] {
        if let Some(lnk) = lnk {
            if want {
                let _ = make_shortcut(&lnk, &exe);
            } else {
                let _ = std::fs::remove_file(lnk);
            }
        }
    }
    let auto = if opts.autostart {
        startup::register_current()
    } else {
        startup::disable()
    };
    if res.is_ok() && auto.is_ok() { 0 } else { 1 }
}

/// Les options de l'installation en place (pour une mise à jour sans rien redemander).
pub fn current_options() -> Options {
    Options {
        desktop: desktop_shortcut().is_some_and(|p| p.exists()),
        start_menu: start_menu_shortcut().is_some_and(|p| p.exists()),
        autostart: startup::is_enabled(),
    }
}

/// Le dossier où Mixeur est déjà installé, s'il l'est.
pub fn existing_install() -> Option<PathBuf> {
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(UNINSTALL_KEY)
        .ok()?;
    startup::install_dir()
}

/// Vérifie qu'on peut écrire dans ce dossier (sans droits administrateur).
pub fn check_writable(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| {
        trf!("Impossible de créer ce dossier ({}). Choisis-en un dans ton dossier personnel.", e)
    })?;
    let probe = dir.join(".mixeur-test");
    std::fs::write(&probe, b"ok").map_err(|_| {
        tr("Ce dossier demande des droits administrateur (Program Files, par exemple). \
         Choisis-en un autre.")
            .to_string()
    })?;
    let _ = std::fs::remove_file(probe);
    Ok(())
}

fn write_retry(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut last = Ok(());
    for _ in 0..20 {
        last = std::fs::write(path, bytes);
        if last.is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    last
}

/// L'installation elle-même (depuis l'assistant). Retourne le chemin de mixeur.exe installé.
pub fn install_to(dir: &Path, opts: Options) -> Result<PathBuf, String> {
    check_writable(dir)?;
    // Mixeur ouvert : on le ferme, sinon ses fichiers sont verrouillés.
    tray::quit_existing();
    let src = std::env::current_exe().map_err(|e| e.to_string())?;
    let src_dir = src.parent().unwrap_or(Path::new("."));
    let exe = dir.join("mixeur.exe");
    for (from, to) in [
        (src.clone(), exe.clone()),
        (src_dir.join("mixeur_apo.dll"), dir.join("mixeur_apo.dll")),
    ] {
        let bytes = std::fs::read(&from).map_err(|e| trf!("lecture de {} : {}", format_args!("{from:?}"), e))?;
        write_retry(&to, &bytes).map_err(|e| trf!("copie vers {} : {}", format_args!("{to:?}"), e))?;
    }
    let mut cmd = Command::new(&exe);
    cmd.arg("--install-finish");
    if opts.desktop {
        cmd.arg("--desktop");
    }
    if opts.start_menu {
        cmd.arg("--start-menu");
    }
    if opts.autostart {
        cmd.arg("--autostart");
    }
    match cmd.status() {
        Ok(s) if s.success() => Ok(exe),
        Ok(_) => Err(tr("Mixeur est copié, mais l'inscription dans Windows a échoué.").into()),
        Err(e) => Err(trf!("lancement de la copie installée impossible : {}", e)),
    }
}

/// Toute la désinstallation, sauf l'effacement du dossier (fait après la fermeture).
pub fn uninstall(remove_settings: bool) -> Result<(), String> {
    tray::quit_existing();
    // L'APO d'abord : une seule fenêtre UAC pour tous les périphériques.
    if system::list_endpoints().iter().any(|e| e.installed) {
        match system::run_elevated(&["--apo-uninstall-all".to_string()]) {
            Ok(0) => {}
            _ => {
                return Err(
                    tr("L'APO n'a pas pu être retiré : la fenêtre d'autorisation de Windows a été \
                     refusée. Rien n'a été désinstallé.")
                        .into(),
                );
            }
        }
    }
    let _ = startup::disable();
    for lnk in [start_menu_shortcut(), desktop_shortcut()]
        .into_iter()
        .flatten()
    {
        let _ = std::fs::remove_file(lnk);
    }
    let _ = RegKey::predef(HKEY_CURRENT_USER).delete_subkey_all(UNINSTALL_KEY);
    if remove_settings && let Some(appdata) = std::env::var_os("APPDATA") {
        let _ = std::fs::remove_dir_all(PathBuf::from(appdata).join("Mixeur"));
    }
    Ok(())
}

/// Les fichiers que Mixeur dépose : les seuls qu'on efface. Jamais "tout le dossier", il a pu
/// être choisi par l'utilisateur et contenir autre chose.
const FILES: [&str; 2] = ["mixeur.exe", "mixeur_apo.dll"];

/// Un exécutable ne peut pas s'effacer lui-même : un `cmd` caché efface ses fichiers
/// 2 secondes après notre sortie, puis le dossier s'il est vide.
pub fn delete_after_exit(dir: &Path) {
    let _ = delete_command(dir).spawn();
}

fn delete_command(dir: &Path) -> Command {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let files = FILES.map(|f| format!("\"{}\"", dir.join(f).display()));
    let sys = system::system_dir();
    let mut cmd = Command::new(sys.join("cmd.exe"));
    // `raw_arg` : `cmd` ne comprend pas les guillemets échappés (\") que `arg` produirait.
    cmd.raw_arg(format!(
        "/d /c \"ping 127.0.0.1 -n 3 > nul & del /q {} & rmdir \"{}\"\"",
        files.join(" "),
        dir.display()
    ))
    // `cmd` cherche `ping` d'abord dans le dossier courant : pas un dossier ouvert à tous.
    .current_dir(sys)
    .creation_flags(CREATE_NO_WINDOW);
    cmd
}

/// Efface les restes d'anciennes installations dans le dossier temporaire (`MixeurSetup-1234`),
/// vieux de plus d'une heure : un assistant encore ouvert n'est pas touché.
pub fn clean_old_payloads() {
    clean_payloads_in(&std::env::temp_dir(), Duration::from_secs(3600));
}

fn clean_payloads_in(temp: &Path, older_than: Duration) {
    for e in std::fs::read_dir(temp).into_iter().flatten().flatten() {
        let ours = e
            .file_name()
            .to_string_lossy()
            .strip_prefix("MixeurSetup-")
            .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()));
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|t| t.elapsed().is_ok_and(|d| d >= older_than));
        if ours && old {
            for f in FILES {
                let _ = std::fs::remove_file(e.path().join(f));
            }
            let _ = std::fs::remove_dir(e.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        let d = std::env::temp_dir()
            .join(format!("mixeur test {}", std::process::id()))
            .join(name);
        std::fs::create_dir_all(&d).unwrap();
        for f in FILES {
            std::fs::write(d.join(f), b"x").unwrap();
        }
        d
    }

    #[test]
    fn deletes_only_our_files() {
        let (empty, shared) = (folder("a effacer"), folder("dossier choisi"));
        std::fs::write(shared.join("photo.jpg"), b"x").unwrap();
        let mut jobs = [&empty, &shared].map(|d| delete_command(d).spawn().unwrap());
        for j in &mut jobs {
            let _ = j.wait();
        }
        assert!(!empty.exists());
        assert!(shared.join("photo.jpg").exists() && !shared.join("mixeur.exe").exists());
        let _ = std::fs::remove_dir_all(shared);
    }

    #[test]
    fn cleans_old_setup_folders() {
        let ours = folder("temp/MixeurSetup-123");
        let other = folder("temp/MixeurSetup-perso");
        let temp = ours.parent().unwrap();
        clean_payloads_in(temp, Duration::from_secs(3600));
        assert!(ours.exists(), "trop récent : on n'y touche pas");
        clean_payloads_in(temp, Duration::ZERO);
        assert!(!ours.exists() && other.exists());
        let _ = std::fs::remove_dir_all(temp);
    }
}
