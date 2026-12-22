//! Fenêtre Windows "Ouvrir" pour choisir des sons (sans dépendance : l'API COM du système).

use std::path::PathBuf;

use crate::lang::tr;

use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoTaskMemFree, CoUninitialize,
};
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{
    FOS_ALLOWMULTISELECT, FOS_FILEMUSTEXIST, FileOpenDialog, IFileOpenDialog, SIGDN_FILESYSPATH,
};
use windows::core::{HSTRING, PCWSTR, w};

pub const AUDIO_EXTENSIONS: [&str; 8] = ["mp3", "wav", "ogg", "flac", "m4a", "aac", "opus", "mp4"];

/// Bloque jusqu'à la fermeture de la fenêtre : à appeler depuis un thread à part.
pub fn pick_audio_files() -> Vec<PathBuf> {
    let mut out = Vec::new();
    unsafe {
        let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let res: windows::core::Result<()> = (|| {
            let dlg: IFileOpenDialog =
                CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
            dlg.SetTitle(&HSTRING::from(tr("Ajouter des sons à la soundboard")))?;
            let (sounds, all) = (
                HSTRING::from(tr("Sons")),
                HSTRING::from(tr("Tous les fichiers")),
            );
            dlg.SetFileTypes(&[
                COMDLG_FILTERSPEC {
                    pszName: PCWSTR(sounds.as_ptr()),
                    pszSpec: w!("*.mp3;*.wav;*.ogg;*.flac;*.m4a;*.aac;*.mp4"),
                },
                COMDLG_FILTERSPEC {
                    pszName: PCWSTR(all.as_ptr()),
                    pszSpec: w!("*.*"),
                },
            ])?;
            dlg.SetOptions(dlg.GetOptions()? | FOS_ALLOWMULTISELECT | FOS_FILEMUSTEXIST)?;
            dlg.Show(None)?; // Annuler = erreur : on ne renvoie rien.
            let items = dlg.GetResults()?;
            for i in 0..items.GetCount()? {
                let path = items.GetItemAt(i)?.GetDisplayName(SIGDN_FILESYSPATH)?;
                if let Ok(s) = path.to_string() {
                    out.push(PathBuf::from(s));
                }
                CoTaskMemFree(Some(path.0 as _));
            }
            Ok(())
        })();
        let _ = res;
        if init.is_ok() {
            CoUninitialize();
        }
    }
    out
}

pub fn is_audio(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| AUDIO_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
}

/// Fenêtre Windows "Choisir un dossier". Bloquante : à appeler depuis un thread à part.
pub fn pick_folder() -> Option<PathBuf> {
    use windows::Win32::UI::Shell::FOS_PICKFOLDERS;
    unsafe {
        let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let res: windows::core::Result<PathBuf> = (|| {
            let dlg: IFileOpenDialog =
                CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
            dlg.SetTitle(&HSTRING::from(tr("Où installer Mixeur ?")))?;
            dlg.SetOptions(dlg.GetOptions()? | FOS_PICKFOLDERS)?;
            dlg.Show(None)?;
            let path = dlg.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
            let s = path.to_string();
            CoTaskMemFree(Some(path.0 as _));
            Ok(PathBuf::from(s.unwrap_or_default()))
        })();
        if init.is_ok() {
            CoUninitialize();
        }
        res.ok().filter(|p| !p.as_os_str().is_empty())
    }
}
