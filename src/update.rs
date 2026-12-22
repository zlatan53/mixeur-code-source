//! Mises à jour : Mixeur regarde la dernière version publiée sur GitHub, la télécharge,
//! **vérifie qu'elle est signée avec ta clé**, puis lance l'installateur en mode mise à jour.
//!
//! - Réseau : WinHTTP, la pile intégrée à Windows (proxy et certificats du système, aucune
//!   bibliothèque en plus) ;
//! - Sécurité : signature ed25519. La clé publique (`release-key.pub`) est embarquée dans
//!   Mixeur ; une version qui n'est pas signée par ta clé privée est refusée, même si
//!   quelqu'un arrivait à la publier sur le dépôt.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::lang::tr;
use crate::trf;

use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use windows::Win32::Networking::WinHttp::*;
use windows::core::{HSTRING, PCWSTR, w};

/// Le dépôt public où sont publiées les versions (seulement les installateurs).
/// Même fichier que celui lu par build-installer.ps1 : une seule source.
pub const REPO: &str = include_str!("../release-repo.txt").trim_ascii();
const PUBLIC_KEY: &str = include_str!("../release-key.pub");
const SETUP_ASSET: &str = "MixeurSetup.exe";
/// Aucun fichier publié n'approche cette taille : au-delà, on arrête de télécharger.
const MAX_DOWNLOAD: usize = 200 << 20;

/// La version, écrite dans mixeur.exe donc dans l'installateur, donc couverte par la signature.
/// Sans elle, une ancienne version (bien signée) pourrait être republiée sous un numéro récent.
const VERSION_TAG: &str = "MixeurReleaseVersion=";
const VERSION_MARK: &str = concat!("MixeurReleaseVersion=", env!("CARGO_PKG_VERSION"), ";");

#[derive(Clone, Debug)]
pub struct Release {
    pub version: String,
    pub notes: String,
    setup_url: String,
    sig_url: String,
}

pub fn current_version() -> &'static str {
    // Sans cet usage, l'optimiseur retire l'étiquette de l'exécutable final.
    std::hint::black_box(VERSION_MARK);
    env!("CARGO_PKG_VERSION")
}

fn parse_version(v: &str) -> Option<(u32, u32, u32)> {
    let mut it = v.trim().trim_start_matches('v').split('.');
    let n = |s: Option<&str>| s.and_then(|x| x.split('-').next()?.parse().ok());
    Some((
        n(it.next())?,
        n(it.next()).unwrap_or(0),
        n(it.next()).unwrap_or(0),
    ))
}

/// `remote` est strictement plus récent que `local` (jamais de retour en arrière).
pub fn is_newer(remote: &str, local: &str) -> bool {
    matches!((parse_version(remote), parse_version(local)), (Some(r), Some(l)) if r > l)
}

/// GET en HTTPS via WinHTTP. Suit les redirections (les fichiers de GitHub en font une).
fn http_get(url: &str, accept: &str) -> Result<(u32, Vec<u8>), String> {
    let rest = url
        .strip_prefix("https://")
        .ok_or(tr("seules les adresses https sont acceptées"))?;
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let path = format!("/{path}");
    unsafe {
        let session = WinHttpOpen(
            w!("Mixeur-Updater"),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        );
        if session.is_null() {
            return Err(tr("WinHTTP indisponible").into());
        }
        let close = |h: *mut core::ffi::c_void| {
            if !h.is_null() {
                let _ = WinHttpCloseHandle(h);
            }
        };
        let connect = WinHttpConnect(
            session,
            &HSTRING::from(host),
            INTERNET_DEFAULT_HTTPS_PORT,
            0,
        );
        let request = if connect.is_null() {
            std::ptr::null_mut()
        } else {
            WinHttpOpenRequest(
                connect,
                w!("GET"),
                &HSTRING::from(path),
                PCWSTR::null(),
                PCWSTR::null(),
                std::ptr::null(),
                WINHTTP_FLAG_SECURE,
            )
        };
        let result = (|| -> Result<(u32, Vec<u8>), String> {
            if request.is_null() {
                return Err(trf!("connexion à {} impossible", host));
            }
            let headers: Vec<u16> = format!("Accept: {accept}\r\nUser-Agent: Mixeur-Updater\r\n")
                .encode_utf16()
                .collect();
            WinHttpSendRequest(request, Some(&headers), None, 0, 0, 0)
                .map_err(|e| trf!("pas de connexion Internet ? ({})", e))?;
            WinHttpReceiveResponse(request, std::ptr::null_mut())
                .map_err(|e| trf!("pas de réponse de {} ({})", host, e))?;
            let mut status = 0u32;
            let mut size = 4u32;
            let mut index = 0u32;
            let _ = WinHttpQueryHeaders(
                request,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                PCWSTR::null(),
                Some(&mut status as *mut u32 as *mut _),
                &mut size,
                &mut index,
            );
            let mut body = Vec::new();
            loop {
                let mut avail = 0u32;
                WinHttpQueryDataAvailable(request, &mut avail).map_err(|e| e.to_string())?;
                if avail == 0 {
                    break;
                }
                let start = body.len();
                if start + avail as usize > MAX_DOWNLOAD {
                    return Err(trf!("réponse illisible ({})", "> 200 Mo"));
                }
                body.resize(start + avail as usize, 0);
                let mut read = 0u32;
                WinHttpReadData(
                    request,
                    body[start..].as_mut_ptr() as *mut _,
                    avail,
                    &mut read,
                )
                .map_err(|e| e.to_string())?;
                body.truncate(start + read as usize);
            }
            Ok((status, body))
        })();
        close(request);
        close(connect);
        close(session);
        result
    }
}

/// La dernière version publiée, si elle est plus récente que celle-ci.
pub fn check() -> Result<Option<Release>, String> {
    let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    let (status, body) = http_get(&url, "application/vnd.github+json")?;
    if status == 404 {
        return Ok(None); // aucune version publiée pour l'instant
    }
    if status != 200 {
        return Err(trf!("GitHub a répondu {}", status));
    }
    let json: serde_json::Value =
        serde_json::from_slice(&body).map_err(|e| trf!("réponse illisible ({})", e))?;
    let version = json["tag_name"]
        .as_str()
        .unwrap_or("")
        .trim_start_matches('v')
        .to_string();
    if !is_newer(&version, current_version()) {
        return Ok(None);
    }
    let asset = |name: &str| {
        json["assets"].as_array().and_then(|a| {
            a.iter()
                .find(|x| x["name"].as_str() == Some(name))
                .and_then(|x| x["browser_download_url"].as_str())
                .map(str::to_owned)
        })
    };
    let (Some(setup_url), Some(sig_url)) =
        (asset(SETUP_ASSET), asset(&format!("{SETUP_ASSET}.sig")))
    else {
        return Err(trf!("la version {} est incomplète (installateur ou signature manquant)", version));
    };
    Ok(Some(Release {
        version,
        notes: json["body"].as_str().unwrap_or("").trim().to_string(),
        setup_url,
        sig_url,
    }))
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    let s = s.trim();
    (s.len() % 2 == 0).then(|| {
        (0..s.len() / 2)
            .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok())
            .collect()
    })?
}

/// Vrai si `sig_hex` est une signature valide de `data` par ta clé de publication.
pub fn signature_ok(data: &[u8], sig_hex: &str) -> bool {
    let Some(key) = unhex(PUBLIC_KEY)
        .and_then(|k| <[u8; 32]>::try_from(k).ok())
        .and_then(|k| VerifyingKey::from_bytes(&k).ok())
    else {
        return false;
    };
    let Some(sig) = unhex(sig_hex).and_then(|s| <[u8; 64]>::try_from(s).ok()) else {
        return false;
    };
    key.verify(data, &Signature::from_bytes(&sig)).is_ok()
}

/// La version inscrite dans un installateur.
fn embedded_version(setup: &[u8]) -> Option<&str> {
    let tag = VERSION_TAG.as_bytes();
    setup
        .windows(tag.len())
        .enumerate()
        .filter(|(_, w)| *w == tag)
        .find_map(|(i, _)| {
            let rest = &setup[i + tag.len()..];
            let end = rest.iter().take(16).position(|c| *c == b';')?;
            let v = std::str::from_utf8(&rest[..end]).ok()?;
            v.bytes().all(|c| c.is_ascii_digit() || c == b'.').then_some(v)
        })
}

/// Télécharge l'installateur et sa signature, vérifie, et retourne le chemin de l'installateur.
pub fn download(r: &Release) -> Result<PathBuf, String> {
    let (s1, setup) = http_get(&r.setup_url, "application/octet-stream")?;
    let (s2, sig) = http_get(&r.sig_url, "application/octet-stream")?;
    if s1 != 200 || s2 != 200 || setup.is_empty() {
        return Err(trf!("téléchargement impossible (réponses {} / {})", s1, s2));
    }
    // Signé par ta clé, et bien la version annoncée.
    if !signature_ok(&setup, &String::from_utf8_lossy(&sig))
        || embedded_version(&setup) != Some(r.version.as_str())
    {
        return Err(
            tr("la mise à jour téléchargée n'est pas signée avec ta clé : elle est refusée par sécurité.")
                .into(),
        );
    }
    let dir = std::env::temp_dir().join("MixeurUpdate");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join(SETUP_ASSET);
    std::fs::write(&path, setup).map_err(|e| e.to_string())?;
    Ok(path)
}

/// Les nouveautés dans la langue voulue. Les notes ont une partie par langue, sous un titre
/// `## English`, `## Français`… ; à défaut l'anglais, et sans titre, tout le texte.
pub fn notes_in<'a>(notes: &'a str, language: &str) -> &'a str {
    let part = |name: &str| {
        let mut parts = notes.split("## ").skip(1);
        parts.find_map(|p| p.trim_start().strip_prefix(name)).map(str::trim)
    };
    part(language).or_else(|| part("English")).unwrap_or(notes)
}

/// Vérification automatique : au lancement, puis toutes les 6 heures.
pub const CHECK_EVERY: u64 = 6 * 3600;
/// Rappel (fenêtre ou notification Windows) tant que la mise à jour n'est pas faite.
const REMIND_EVERY: u64 = 4 * 3600;

/// Délai entre deux rappels (debug + MIXEUR_FAKE_UPDATE : 20 s, pour tester les notifications).
pub fn remind_every() -> u64 {
    if fake_mode() { 20 } else { REMIND_EVERY }
}

fn fake_mode() -> bool {
    cfg!(debug_assertions) && std::env::var_os("MIXEUR_FAKE_UPDATE").is_some()
}

pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// État partagé entre l'interface et le fil de surveillance.
///
/// Le fil est indispensable : quand Mixeur est caché dans la zone de notification, l'interface
/// ne tourne plus du tout, mais il faut quand même vérifier et rappeler qu'une version attend.
#[derive(Default)]
pub struct Watch {
    found: Mutex<Option<Release>>,
    pub auto: AtomicBool,
    pub last_check: AtomicU64,
    /// Pas de rappel avant ce moment (secondes depuis 1970) ; "Plus tard" le repousse.
    pub remind_at: AtomicU64,
}

impl Watch {
    pub fn found(&self) -> Option<Release> {
        self.found.lock().ok()?.clone()
    }

    pub fn set_found(&self, r: Option<Release>) {
        if let Ok(mut f) = self.found.lock() {
            *f = r;
        }
    }

    /// C'est l'heure de rappeler (et on note le prochain rappel).
    pub fn take_reminder(&self) -> bool {
        let now = now_secs();
        if now < self.remind_at.load(Ordering::Relaxed) {
            return false;
        }
        self.remind_at.store(now + remind_every(), Ordering::Relaxed);
        true
    }
}

/// Lance le fil de surveillance. `remind(version)` affiche un rappel et retourne `false` s'il
/// n'a rien pu faire (fenêtre ouverte : c'est l'interface qui montre sa propre fenêtre).
pub fn spawn_watcher(watch: Arc<Watch>, remind: impl Fn(&str) -> bool + Send + 'static) {
    // (Debug : MIXEUR_FAKE_UPDATE=1 simule une version 9.9.9, pour voir l'interface.)
    if fake_mode() {
        watch.set_found(Some(Release {
            version: "9.9.9".into(),
            notes: "- Bouton de mise à jour dans la barre de titre\n- Rappels quand une version attend".into(),
            setup_url: String::new(),
            sig_url: String::new(),
        }));
        watch.remind_at.store(0, Ordering::Relaxed);
    }
    let _ = std::thread::Builder::new()
        .name("update-watch".into())
        .spawn(move || {
            // Le temps que la fenêtre s'affiche : sinon on la croirait cachée et on enverrait
            // une notification Windows alors que l'interface va montrer sa propre fenêtre.
            std::thread::sleep(std::time::Duration::from_secs(5));
            let mut next_check = 0;
            loop {
                let now = now_secs();
                if watch.auto.load(Ordering::Relaxed) && now >= next_check {
                    next_check = now + CHECK_EVERY;
                    if let Ok(found) = check() {
                        watch.last_check.store(now, Ordering::Relaxed);
                        if found.is_some() {
                            watch.set_found(found);
                        }
                    }
                }
                if let Some(r) = watch.found()
                    && now >= watch.remind_at.load(Ordering::Relaxed)
                    && remind(&r.version)
                {
                    watch.remind_at.store(now + remind_every(), Ordering::Relaxed);
                }
                std::thread::sleep(std::time::Duration::from_secs(if fake_mode() { 5 } else { 60 }));
            }
        });
}

/// Lance l'installateur en mode mise à jour (il fermera ce Mixeur, puis relancera le nouveau).
pub fn launch(setup: &Path) -> Result<(), String> {
    std::process::Command::new(setup)
        .arg("--update")
        .spawn()
        .map(|_| ())
        .map_err(|e| trf!("lancement de la mise à jour impossible : {}", e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notes_follow_the_language() {
        let n = "## English\r\n- Hello\r\n- You\r\n\r\n## Français\r\n- Salut";
        assert_eq!(notes_in(n, "Français"), "- Salut");
        assert_eq!(notes_in(n, "English"), "- Hello\r\n- You");
        assert_eq!(notes_in(n, "Deutsch"), "- Hello\r\n- You");
        assert_eq!(notes_in("- vieilles notes", "English"), "- vieilles notes");
    }

    #[test]
    fn versions_compare() {
        assert!(is_newer("0.2.0", "0.1.0"));
        assert!(is_newer("v1.0.0", "0.9.9"));
        assert!(is_newer("0.1.10", "0.1.9"));
        assert!(!is_newer("0.1.0", "0.1.0"));
        assert!(!is_newer("0.0.9", "0.1.0"));
        assert!(!is_newer("n'importe quoi", "0.1.0"));
    }

    #[test]
    fn version_is_read_from_the_installer() {
        assert_eq!(embedded_version(VERSION_MARK.as_bytes()), Some(current_version()));
        // L'étiquette seule (celle que cherche ce code) est aussi dans l'exécutable.
        let file = b"..MixeurReleaseVersion=abc\0..MixeurReleaseVersion=1.2.3;..";
        assert_eq!(embedded_version(file), Some("1.2.3"));
        assert_eq!(embedded_version(b"MixeurReleaseVersion="), None);
        assert_eq!(embedded_version(b"rien"), None);
    }

    #[test]
    fn rejects_bad_signatures() {
        assert!(!signature_ok(b"donnees", "00"));
        assert!(!signature_ok(b"donnees", &"ab".repeat(64)));
    }
}
