//! Intégration Windows : installe / retire l'APO Mixeur sur un périphérique.
//!
//! Ce que l'installation change (et que la désinstallation remet exactement) :
//!  1. copie `mixeur_apo.dll` dans `C:\Program Files\Mixeur\` (audiodg.exe ne peut
//!     pas lire une DLL rangée dans ton profil) ;
//!  2. déclare la DLL à COM et au moteur audio (HKLM\SOFTWARE\Classes) ;
//!  3. branche notre APO comme effet "endpoint" du périphérique. Windows ne charge
//!     pas un APO hors driver depuis les listes CompositeFX : on met ces listes de
//!     côté (effets Realtek / Nahimic en pause sur ce périphérique) et on utilise la
//!     clé simple. Toutes les valeurs d'origine sont sauvegardées dans
//!     HKLM\SOFTWARE\Mixeur\Backup ;
//!  4. redémarre le service audio de Windows pour qu'il recharge la chaîne.
//!
//! Les étapes 1 à 4 demandent les droits admin : l'interface relance
//! `mixeur.exe --apo-install …` via une fenêtre UAC que l'utilisateur valide.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::install::known_folder;
use crate::lang::tr;

use windows::Win32::UI::Shell::{FOLDERID_ProgramData, FOLDERID_ProgramFiles, FOLDERID_System};

use anyhow::{Context, anyhow, bail};
use winreg::RegKey;
use winreg::enums::*;

/// Doit correspondre à `CLSID_MIXEUR_APO` dans apo/src/lib.rs.
pub const APO_CLSID: &str = "{DB766085-8B93-42AF-BFEC-6DC2A0F6C520}";
/// Le même, comme effet "de flux" (égaliseur par application).
pub const STREAM_CLSID: &str = "{DB766086-8B93-42AF-BFEC-6DC2A0F6C520}";
const IID_IAUDIOPROCESSINGOBJECT: &str = "{FD7F2B29-24D0-4B5C-B177-592C39F9CA10}";

const MMDEVICES: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\MMDevices\Audio";
const PKEY_DEVICE_FRIENDLY_NAME: &str = "{a45c254e-df1c-4efd-8020-67d146a850e0},2";
/// PKEY_CompositeFX_EndpointEffectClsid : effets appliqués à tout le son du périphérique.
const FX_COMPOSITE_EFX: &str = "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},15";
/// PKEY_FX_EndpointEffectClsid : forme "simple" (un seul effet). C'est là qu'on se branche.
const FX_LEGACY_EFX: &str = "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},7";
/// PKEY_FX_StreamEffectClsid : un effet par application qui joue, avant le mélange.
const FX_LEGACY_SFX: &str = "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},5";
/// Toutes les listes CompositeFX : SFX, MFX, EFX, détection de mot-clé, offload.
const FX_COMPOSITE_ALL: [&str; 8] = [
    "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},13",
    "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},14",
    "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},15",
    "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},16",
    "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},17",
    "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},18",
    "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},19",
    "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},20",
];
/// Les clés simples : LFX/GFX (1, 2), SFX (5), MFX (6), EFX (7), mot-clé / offload (8 à 12).
const FX_LEGACY_ALL: [&str; 10] = [
    "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},1",
    "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},2",
    "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},5",
    "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},6",
    "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},7",
    "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},8",
    "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},9",
    "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},10",
    "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},11",
    "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},12",
];
/// PKEY_EFX_ProcessingModes_Supported_For_Streaming : modes dans lesquels l'effet endpoint s'applique.
const FX_EFX_MODES: &str = "{d3993a3f-99c2-4402-b5ec-a92a0367664b},7";
/// PKEY_SFX_ProcessingModes_Supported_For_Streaming : la même chose pour l'effet de flux.
const FX_SFX_MODES: &str = "{d3993a3f-99c2-4402-b5ec-a92a0367664b},5";
/// AUDIO_SIGNALPROCESSINGMODE_DEFAULT.
const MODE_DEFAULT: &str = "{C18E2F7E-933D-4965-B7D1-1EEF228D2AF3}";
const BACKUP_KEY: &str = r"SOFTWARE\Mixeur\Backup";
const ABSENT_MARKER: &str = "absent";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Flow {
    Render,
    Capture,
}

impl Flow {
    fn key(self) -> &'static str {
        match self {
            Flow::Render => "Render",
            Flow::Capture => "Capture",
        }
    }
    pub fn parse(s: &str) -> Option<Flow> {
        match s {
            "Render" => Some(Flow::Render),
            "Capture" => Some(Flow::Capture),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Endpoint {
    pub guid: String,
    pub flow: Flow,
    pub name: String,
    pub installed: bool,
    /// L'effet de flux est branché : l'égaliseur par application est possible.
    pub per_app: bool,
}

fn hklm() -> RegKey {
    RegKey::predef(HKEY_LOCAL_MACHINE)
}

fn contains_clsid(list: &[String]) -> bool {
    list.iter().any(|s| s.eq_ignore_ascii_case(APO_CLSID))
}

/// (Debug : MIXEUR_DEMO montre deux faux périphériques, pour les captures d'écran. Le vrai son
/// n'est jamais touché, et rien n'est enregistré pour eux.)
pub fn demo() -> bool {
    cfg!(debug_assertions) && std::env::var_os("MIXEUR_DEMO").is_some()
}

/// Les périphériques actifs et si l'APO est branché dessus (lecture seule, sans admin).
pub fn list_endpoints() -> Vec<Endpoint> {
    if demo() {
        return [(1, Flow::Render, "Casque (démo)"), (2, Flow::Capture, "Microphone (démo)")]
            .map(|(n, flow, name)| Endpoint {
                guid: format!("{{00000000-0000-0000-0000-{n:012}}}"),
                flow,
                name: name.into(),
                installed: true,
                per_app: flow == Flow::Render,
            })
            .into();
    }
    let mut out = Vec::new();
    for flow in [Flow::Render, Flow::Capture] {
        let Ok(root) =
            hklm().open_subkey_with_flags(format!(r"{MMDEVICES}\{}", flow.key()), KEY_READ)
        else {
            continue;
        };
        for guid in root.enum_keys().flatten() {
            let Ok(dev) = root.open_subkey_with_flags(&guid, KEY_READ) else {
                continue;
            };
            if dev.get_value::<u32, _>("DeviceState").unwrap_or(0) != 1 {
                continue; // débranché ou désactivé
            }
            let name = dev
                .open_subkey_with_flags("Properties", KEY_READ)
                .and_then(|p| p.get_value::<String, _>(PKEY_DEVICE_FRIENDLY_NAME))
                .unwrap_or_else(|_| guid.clone());
            let installed = dev
                .open_subkey_with_flags("FxProperties", KEY_READ)
                .is_ok_and(|fx| {
                    fx.get_value::<String, _>(FX_LEGACY_EFX)
                        .is_ok_and(|v| v.eq_ignore_ascii_case(APO_CLSID))
                        || fx
                            .get_value::<Vec<String>, _>(FX_COMPOSITE_EFX)
                            .is_ok_and(|l| contains_clsid(&l))
                });
            let per_app = installed
                && dev
                    .open_subkey_with_flags("FxProperties", KEY_READ)
                    .and_then(|fx| fx.get_value::<String, _>(FX_LEGACY_SFX))
                    .is_ok_and(|v| v.eq_ignore_ascii_case(STREAM_CLSID));
            out.push(Endpoint {
                guid,
                flow,
                name,
                installed,
                per_app,
            });
        }
    }
    out
}

// Les dossiers sont demandés à Windows, pas aux variables d'environnement : n'importe quel
// programme de ton compte peut changer celles-ci, et on s'en sert avec les droits admin.

fn program_files_dir() -> PathBuf {
    known_folder(&FOLDERID_ProgramFiles)
        .unwrap_or_else(|| r"C:\Program Files".into())
        .join("Mixeur")
}

pub fn program_data_dir() -> PathBuf {
    known_folder(&FOLDERID_ProgramData)
        .unwrap_or_else(|| r"C:\ProgramData".into())
        .join("Mixeur")
}

/// `C:\Windows\System32`.
pub fn system_dir() -> PathBuf {
    known_folder(&FOLDERID_System).unwrap_or_else(|| r"C:\Windows\System32".into())
}

/// Le journal des opérations admin, dans un dossier où seul l'admin peut écrire.
fn install_log_path() -> PathBuf {
    program_files_dir().join("install.log")
}

fn installed_dll() -> PathBuf {
    program_files_dir().join("mixeur_apo.dll")
}

/// Un programme de Windows, par son chemin complet (sinon Windows le cherche d'abord à côté de
/// `mixeur.exe`, où un autre programme pourrait déposer un faux) et sans hériter de
/// l'environnement du compte, qui peut faire charger du code à PowerShell.
fn system_command(relative: &str) -> Command {
    let sys = system_dir();
    let windows = sys.parent().unwrap_or(&sys).to_path_buf();
    let mut cmd = Command::new(sys.join(relative));
    cmd.env_clear()
        .env("SystemRoot", &windows)
        .env("windir", &windows)
        .env("TEMP", windows.join("Temp"))
        .env("TMP", windows.join("Temp"))
        .env("PATH", &sys)
        .env("PATHEXT", ".COM;.EXE")
        .current_dir(&sys);
    cmd
}

fn run(cmd: &str, args: &[&str]) -> anyhow::Result<()> {
    let st = system_command(cmd)
        .args(args)
        .status()
        .with_context(|| format!("lancement de {cmd}"))?;
    if !st.success() {
        bail!("{cmd} {} a échoué ({st})", args.join(" "));
    }
    Ok(())
}

fn powershell(script: &str) -> anyhow::Result<()> {
    // Seulement les modules livrés avec Windows, jamais ceux du dossier Documents.
    let script = format!(r#"$env:PSModulePath = "$PSHOME\Modules"; {script}"#);
    run(
        r"WindowsPowerShell\v1.0\powershell.exe",
        &["-NoProfile", "-NonInteractive", "-Command", &script],
    )
}

fn stop_audio() -> anyhow::Result<()> {
    powershell("Stop-Service -Name Audiosrv -Force")
}

fn start_audio() -> anyhow::Result<()> {
    powershell("Start-Service -Name AudioEndpointBuilder; Start-Service -Name Audiosrv")
}

/// Dossier de journal accessible au service audio (LOCAL SERVICE, SID S-1-5-19).
fn ensure_program_data() -> anyhow::Result<()> {
    let dir = program_data_dir();
    std::fs::create_dir_all(&dir)?;
    // Tout le monde peut créer un dossier dans ProgramData : si celui-ci renvoie ailleurs, on
    // donnerait des droits sur un dossier qui n'est pas le nôtre.
    if is_redirected(&dir)? {
        bail!("{} est un lien vers un autre dossier", dir.display());
    }
    // L'ancien journal (jusqu'à la 0.1.5) était ici.
    let _ = std::fs::remove_file(dir.join("install.log"));
    run(
        "icacls.exe",
        &[
            &dir.to_string_lossy(),
            "/grant",
            "*S-1-5-19:(OI)(CI)M",
            "/Q",
        ],
    )
}

/// Lien symbolique, jonction ou autre point de renvoi.
fn is_redirected(dir: &Path) -> std::io::Result<bool> {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    Ok(std::fs::symlink_metadata(dir)?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
}

fn copy_dll(src: &Path) -> anyhow::Result<()> {
    let dest = installed_dll();
    std::fs::create_dir_all(dest.parent().unwrap())?;
    // audiodg met parfois une seconde à libérer la DLL après l'arrêt du service.
    let mut last = None;
    for _ in 0..20 {
        match std::fs::copy(src, &dest) {
            Ok(_) => return Ok(()),
            Err(e) => last = Some(e),
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    Err(anyhow!("copie de la DLL impossible : {}", last.unwrap()))
}

fn register_com(dll: &Path) -> anyhow::Result<()> {
    register_class(dll, APO_CLSID, "Mixeur APO")?;
    register_class(dll, STREAM_CLSID, "Mixeur APO (par application)")
}

fn register_class(dll: &Path, id: &str, label: &str) -> anyhow::Result<()> {
    let classes = hklm().open_subkey_with_flags(r"SOFTWARE\Classes", KEY_ALL_ACCESS)?;
    let (clsid, _) = classes.create_subkey(format!(r"CLSID\{id}"))?;
    clsid.set_value("", &label)?;
    let (inproc, _) = clsid.create_subkey("InprocServer32")?;
    inproc.set_value("", &dll.to_string_lossy().to_string())?;
    inproc.set_value("ThreadingModel", &"Both")?;

    let (apo, _) =
        classes.create_subkey(format!(r"AudioEngine\AudioProcessingObjects\{id}"))?;
    apo.set_value("FriendlyName", &"Mixeur")?;
    apo.set_value("Copyright", &"Mixeur")?;
    for (name, v) in [
        ("MajorVersion", 1u32),
        ("MinorVersion", 0),
        ("Flags", 15), // APO_FLAG_DEFAULT | APO_FLAG_INPLACE
        ("MinInputConnections", 1),
        ("MaxInputConnections", 1),
        ("MinOutputConnections", 1),
        ("MaxOutputConnections", 1),
        ("MaxInstances", u32::MAX),
        ("NumAPOInterfaces", 1),
    ] {
        apo.set_value(name, &v)?;
    }
    apo.set_value("APOInterface0", &IID_IAUDIOPROCESSINGOBJECT)?;
    Ok(())
}

fn unregister_com() {
    let Ok(classes) = hklm().open_subkey_with_flags(r"SOFTWARE\Classes", KEY_ALL_ACCESS) else {
        return;
    };
    for id in [APO_CLSID, STREAM_CLSID] {
        let _ = classes.delete_subkey_all(format!(r"CLSID\{id}"));
        let _ = classes.delete_subkey_all(format!(r"AudioEngine\AudioProcessingObjects\{id}"));
    }
}

fn fx_key(flow: Flow, guid: &str) -> anyhow::Result<RegKey> {
    hklm()
        .open_subkey_with_flags(
            format!(r"{MMDEVICES}\{}\{guid}\FxProperties", flow.key()),
            KEY_READ | KEY_SET_VALUE,
        )
        .context("accès aux effets du périphérique")
}

fn backup_key(flow: Flow, guid: &str) -> anyhow::Result<RegKey> {
    Ok(hklm()
        .create_subkey(format!(r"{BACKUP_KEY}\{}\{guid}", flow.key()))?
        .0)
}

/// Sauvegarde une valeur d'effets avant d'y toucher — une seule fois : si une sauvegarde
/// existe déjà (installation précédente), c'est elle qui contient l'original.
fn backup_once(fx: &RegKey, backup: &RegKey, name: &str) -> anyhow::Result<()> {
    let marker = format!("{ABSENT_MARKER}:{name}");
    let already = backup.get_raw_value(name).is_ok()
        || backup.get_value::<String, _>(&marker).is_ok()
        // ancien format (première version) : un seul marqueur "absent" = nom de la valeur
        || backup.get_value::<String, _>(ABSENT_MARKER).is_ok_and(|v| v == name);
    if already {
        return Ok(());
    }
    match fx.get_raw_value(name) {
        Ok(raw) => backup.set_raw_value(name, &raw)?,
        Err(_) => backup.set_value(&marker, &name)?,
    }
    Ok(())
}

/// Branche notre APO comme effet "endpoint" du périphérique.
///
/// Windows ignore les clés d'effets simples dès qu'une liste CompositeFX existe, et
/// ne charge depuis ces listes que des APO fournis par un driver. On met donc les
/// listes composites de côté (sauvegardées) et on déclare notre APO dans la clé
/// simple `PKEY_FX_EndpointEffectClsid` — la méthode éprouvée d'Equalizer APO.
fn attach(flow: Flow, guid: &str) -> anyhow::Result<()> {
    let fx = fx_key(flow, guid)?;
    let backup = backup_key(flow, guid)?;
    for name in FX_COMPOSITE_ALL.iter().chain(FX_LEGACY_ALL.iter()) {
        backup_once(&fx, &backup, name)?;
    }
    for name in FX_COMPOSITE_ALL {
        let _ = fx.delete_value(name);
    }
    for name in FX_LEGACY_ALL {
        if name != FX_LEGACY_EFX {
            let _ = fx.delete_value(name);
        }
    }
    fx.set_value(FX_LEGACY_EFX, &APO_CLSID)?;

    // Modes de traitement acceptés par l'effet endpoint. Le casque déclarait déjà
    // "mode par défaut" ; certains périphériques (le micro) n'ont pas cette clé : on l'ajoute.
    backup_once(&fx, &backup, FX_EFX_MODES)?;
    if fx.get_raw_value(FX_EFX_MODES).is_err() {
        fx.set_value(FX_EFX_MODES, &vec![MODE_DEFAULT.to_string()])?;
    }

    // Sorties : le même APO une deuxième fois, sur chaque application séparément.
    if flow == Flow::Render {
        backup_once(&fx, &backup, FX_SFX_MODES)?;
        if fx.get_raw_value(FX_SFX_MODES).is_err() {
            fx.set_value(FX_SFX_MODES, &vec![MODE_DEFAULT.to_string()])?;
        }
        fx.set_value(FX_LEGACY_SFX, &STREAM_CLSID)?;
    }
    Ok(())
}

/// Remet toutes les valeurs d'effets exactement comme avant.
fn detach(flow: Flow, guid: &str) -> anyhow::Result<()> {
    let fx = fx_key(flow, guid)?;
    let backup_path = format!(r"{BACKUP_KEY}\{}\{guid}", flow.key());
    let Ok(backup) = hklm().open_subkey_with_flags(&backup_path, KEY_READ) else {
        // Pas de sauvegarde : on retire seulement nos traces.
        if fx
            .get_value::<String, _>(FX_LEGACY_EFX)
            .is_ok_and(|v| v.eq_ignore_ascii_case(APO_CLSID))
        {
            let _ = fx.delete_value(FX_LEGACY_EFX);
        }
        if fx
            .get_value::<String, _>(FX_LEGACY_SFX)
            .is_ok_and(|v| v.eq_ignore_ascii_case(STREAM_CLSID))
        {
            let _ = fx.delete_value(FX_LEGACY_SFX);
        }
        return Ok(());
    };
    for item in backup.enum_values().flatten() {
        let (name, raw) = item;
        if let Some(target) = name.strip_prefix(&format!("{ABSENT_MARKER}:")) {
            let _ = fx.delete_value(target);
        } else if name == ABSENT_MARKER {
            if let Ok(target) = backup.get_value::<String, _>(ABSENT_MARKER) {
                let _ = fx.delete_value(target);
            }
        } else {
            fx.set_raw_value(&name, &raw)?;
        }
    }
    let _ = hklm().delete_subkey_all(&backup_path);
    Ok(())
}

fn install_log(msg: &str) {
    use std::io::Write;
    let _ = std::fs::create_dir_all(program_files_dir());
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(install_log_path())
    {
        let _ = writeln!(f, "{msg}");
    }
}

/// [admin] Installe l'APO sur un périphérique.
pub fn install(flow: Flow, guid: &str, dll_src: &Path) -> anyhow::Result<()> {
    if !dll_src.exists() {
        bail!(
            "DLL introuvable : {} (compile avec `cargo build --release`)",
            dll_src.display()
        );
    }
    ensure_program_data()?;
    stop_audio()?;
    let res = (|| -> anyhow::Result<()> {
        copy_dll(dll_src)?;
        register_com(&installed_dll())?;
        attach(flow, guid)?;
        // Les autres périphériques déjà branchés profitent aussi de cette version : une seule
        // autorisation suffit. Un échec chez eux ne doit pas annuler celui qu'on vient de faire.
        for ep in list_endpoints().iter().filter(|e| e.installed && e.guid != guid) {
            if let Err(e) = attach(ep.flow, &ep.guid) {
                install_log(&format!("attention, {} : {e:#}", ep.name));
            }
        }
        Ok(())
    })();
    // Le son doit repartir quoi qu'il arrive.
    let restart = start_audio();
    res?;
    restart
}

/// [admin] Retire l'APO d'un périphérique (et tout le reste si plus personne ne l'utilise).
pub fn uninstall(flow: Flow, guid: &str) -> anyhow::Result<()> {
    stop_audio()?;
    let res = (|| -> anyhow::Result<()> {
        detach(flow, guid)?;
        if !list_endpoints().iter().any(|e| e.installed) {
            unregister_com();
            let _ = std::fs::remove_file(installed_dll());
        }
        Ok(())
    })();
    let restart = start_audio();
    res?;
    restart
}

/// [admin] Désinstallation complète : l'APO retiré de tous les périphériques (effets d'origine
/// restaurés), puis la DLL, son enregistrement, ses sauvegardes et ses fichiers.
pub fn uninstall_all() -> anyhow::Result<()> {
    stop_audio()?;
    let res = (|| -> anyhow::Result<()> {
        for ep in list_endpoints().into_iter().filter(|e| e.installed) {
            detach(ep.flow, &ep.guid)?;
        }
        unregister_com();
        let _ = hklm().delete_subkey_all(r"SOFTWARE\Mixeur");
        Ok(())
    })();
    let restart = start_audio();
    // Une fois le service audio relancé, plus personne ne tient la DLL.
    let _ = std::fs::remove_file(installed_dll());
    let _ = std::fs::remove_file(install_log_path());
    let _ = std::fs::remove_dir(program_files_dir());
    let _ = std::fs::remove_dir_all(program_data_dir());
    res?;
    restart
}

/// Un identifiant de périphérique, `{8-4-4-4-12}` en hexadécimal, et rien d'autre : il sert à
/// former des chemins du registre avec les droits admin.
fn is_guid(s: &str) -> bool {
    s.len() == 38
        && s.bytes().enumerate().all(|(i, c)| match i {
            0 => c == b'{',
            37 => c == b'}',
            9 | 14 | 19 | 24 => c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
}

/// Point d'entrée du mode admin : `mixeur.exe --apo-install <Render|Capture> <guid>`
/// ou `--apo-uninstall <Render|Capture> <guid>`. Retourne `None` si ce n'est pas ce mode.
/// La DLL installée est toujours celle rangée à côté de `mixeur.exe`.
pub fn run_admin_command(args: &[String]) -> Option<i32> {
    let cmd = args.get(1)?.as_str();
    if cmd != "--apo-install" && cmd != "--apo-uninstall" && cmd != "--apo-uninstall-all" {
        return None;
    }
    let res = (|| -> anyhow::Result<()> {
        if cmd == "--apo-uninstall-all" {
            return uninstall_all();
        }
        let flow = Flow::parse(args.get(2).map(String::as_str).unwrap_or(""))
            .context("type de périphérique")?;
        let guid = args.get(3).context("périphérique manquant")?;
        if !is_guid(guid) {
            bail!("identifiant de périphérique invalide");
        }
        if cmd == "--apo-install" {
            install(flow, guid, &built_dll())
        } else {
            uninstall(flow, guid)
        }
    })();
    Some(match res {
        // Tout est retiré : on ne recrée pas un dossier juste pour l'écrire.
        Ok(()) if cmd == "--apo-uninstall-all" => 0,
        Ok(()) => {
            install_log(&format!("OK : {}", args[1..].join(" ")));
            0
        }
        Err(e) => {
            install_log(&format!("ERREUR ({}) : {e:#}", args[1..].join(" ")));
            1
        }
    })
}

/// Relance `mixeur.exe` avec les droits admin (fenêtre UAC) et attend la fin.
/// Retourne le code de sortie (0 = succès).
pub fn run_elevated(args: &[String]) -> anyhow::Result<u32> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject};
    use windows::Win32::UI::Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
    use windows::core::{HSTRING, PCWSTR};

    let exe = HSTRING::from(std::env::current_exe()?.as_os_str());
    let params = HSTRING::from(
        args.iter()
            .map(|a| format!("\"{a}\""))
            .collect::<Vec<_>>()
            .join(" "),
    );
    let verb = HSTRING::from("runas");
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(exe.as_ptr()),
        lpParameters: PCWSTR(params.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    unsafe {
        ShellExecuteExW(&mut info).context(tr("élévation refusée ou impossible"))?;
        if info.hProcess.is_invalid() {
            bail!(tr("processus admin introuvable"));
        }
        WaitForSingleObject(info.hProcess, INFINITE);
        let mut code = 1u32;
        let _ = GetExitCodeProcess(info.hProcess, &mut code);
        let _ = CloseHandle(info.hProcess);
        Ok(code)
    }
}

/// Dernière ligne du journal de l'APO (écrit par la DLL quand Windows la charge).
pub fn apo_last_log() -> Option<String> {
    let text = std::fs::read_to_string(program_data_dir().join("apo.log")).ok()?;
    text.lines().last().map(str::to_owned)
}

/// Dernière ligne du journal d'installation.
pub fn install_last_log() -> Option<String> {
    let text = std::fs::read_to_string(install_log_path()).ok()?;
    text.lines().last().map(str::to_owned)
}

// ═══════════════════ liaison en direct avec l'APO (mémoire partagée) ═══════════════════

use mixeur_dsp::shared::{ApoSettings, SharedBlock, mapping_name, settings_path};
use mixeur_dsp::streams::{self, StreamsBlock};

/// Une zone partagée ouverte par Mixeur. Créée par l'APO : si l'ouverture échoue, c'est que
/// Windows n'a pas (encore) chargé l'APO.
pub struct Link<T> {
    handle: windows::Win32::Foundation::HANDLE,
    view: *mut std::ffi::c_void,
    _block: std::marker::PhantomData<T>,
}

/// Le son de tout un périphérique.
pub type ApoLink = Link<SharedBlock>;
/// Les flux des applications d'un périphérique.
pub type StreamsLink = Link<StreamsBlock>;

/// Ce qu'on doit savoir d'une zone partagée pour l'ouvrir.
pub trait Zone {
    fn name(guid: &str) -> String;
    fn has_magic(&self) -> bool;
    fn valid(&self) -> bool;
}

impl Zone for SharedBlock {
    fn name(guid: &str) -> String {
        mapping_name(guid)
    }
    fn has_magic(&self) -> bool {
        self.magic.load(std::sync::atomic::Ordering::Acquire) == mixeur_dsp::shared::MAGIC
    }
    fn valid(&self) -> bool {
        self.is_valid()
    }
}

impl Zone for StreamsBlock {
    fn name(guid: &str) -> String {
        streams::mapping_name(guid)
    }
    fn has_magic(&self) -> bool {
        self.magic.load(std::sync::atomic::Ordering::Acquire) == streams::MAGIC
    }
    fn valid(&self) -> bool {
        self.is_valid()
    }
}

/// Pourquoi on n'a pas pu rejoindre l'APO.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkError {
    /// Pas de zone partagée : aucune appli n'utilise le périphérique, ou APO pas installé.
    Absent,
    /// La DLL chargée par Windows est d'une ancienne version de Mixeur : à réinstaller.
    Outdated,
}

// La vue mappée reste valide tant que l'objet existe : on peut la passer à un autre thread.
unsafe impl<T> Send for Link<T> {}

impl<T: Zone> Link<T> {
    pub fn open(guid: &str) -> Result<Link<T>, LinkError> {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Memory::{
            FILE_MAP_READ, FILE_MAP_WRITE, MapViewOfFile, OpenFileMappingW,
        };
        use windows::core::HSTRING;
        unsafe {
            // Seulement lecture + écriture : c'est tout ce que l'APO accorde à ton compte.
            let access = FILE_MAP_READ | FILE_MAP_WRITE;
            let handle = OpenFileMappingW(access.0, false, &HSTRING::from(T::name(guid)))
                .map_err(|_| LinkError::Absent)?;
            let view = MapViewOfFile(handle, access, 0, 0, size_of::<T>());
            if view.Value.is_null() {
                // Zone plus petite que la nôtre : créée par une ancienne DLL.
                let _ = CloseHandle(handle);
                return Err(LinkError::Outdated);
            }
            let link = Link::<T> {
                handle,
                view: view.Value,
                _block: std::marker::PhantomData,
            };
            let b = link.block();
            if b.valid() {
                Ok(link)
            } else if b.has_magic() {
                Err(LinkError::Outdated)
            } else {
                Err(LinkError::Absent)
            }
        }
    }

    pub fn block(&self) -> &T {
        unsafe { &*(self.view as *const T) }
    }
}

impl<T> Drop for Link<T> {
    fn drop(&mut self) {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Memory::{MEMORY_MAPPED_VIEW_ADDRESS, UnmapViewOfFile};
        unsafe {
            let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: self.view });
            let _ = CloseHandle(self.handle);
        }
    }
}

fn program_data_str() -> String {
    known_folder(&FOLDERID_ProgramData)
        .map_or_else(|| r"C:\ProgramData".into(), |p| p.to_string_lossy().into_owned())
}

/// Réglages APO sauvegardés d'un périphérique (relus aussi par l'APO au démarrage du son).
/// Le fichier d'un périphérique. L'APO n'y lit que `apo` (avec le volume déjà compensé) et
/// ignore le reste : pas besoin d'une nouvelle DLL.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SavedStrip {
    #[serde(flatten)]
    pub apo: ApoSettings,
    /// Position du fader, quand elle diffère du volume appliqué (protection allumée).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fader_db: Option<f32>,
    #[serde(default)]
    pub headroom: bool,
}

pub fn load_apo_settings(guid: &str) -> Option<SavedStrip> {
    let text = std::fs::read_to_string(settings_path(&program_data_str(), guid)).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn save_apo_settings(guid: &str, s: &SavedStrip) {
    if demo() {
        return;
    }
    let path = PathBuf::from(settings_path(&program_data_str(), guid));
    if let Ok(text) = serde_json::to_string_pretty(s) {
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// L'APO déjà installé doit pouvoir relire ce fichier, et Mixeur relire les anciens.
    #[test]
    fn saved_strip_stays_compatible_with_the_apo() {
        let s = SavedStrip {
            apo: ApoSettings {
                gain_db: -7.5,
                ..Default::default()
            },
            fader_db: Some(-2.5),
            headroom: true,
        };
        let text = serde_json::to_string(&s).unwrap();
        assert_eq!(serde_json::from_str::<ApoSettings>(&text).unwrap(), s.apo);
        assert_eq!(serde_json::from_str::<SavedStrip>(&text).unwrap(), s);
        let old = serde_json::to_string(&s.apo).unwrap();
        let read = serde_json::from_str::<SavedStrip>(&old).unwrap();
        assert_eq!((read.apo, read.fader_db, read.headroom), (s.apo, None, false));
    }

    #[test]
    fn only_real_guids_reach_the_registry() {
        assert!(is_guid("{617b35af-fb79-44f9-b743-249ba92948d3}"));
        for bad in [
            "",
            "{}",
            "617b35af-fb79-44f9-b743-249ba92948d3",
            r"{617b35af-fb79-44f9-b743-249ba92948d3}\..",
            r"{617b35af\fb79-44f9-b743-249ba92948d3}",
            "{617b35af-fb79-44f9-b743-249ba9294éé}",
        ] {
            assert!(!is_guid(bad), "{bad}");
        }
    }

    /// Les commandes admin marchent sans l'environnement du compte (ici sans rien changer).
    #[test]
    fn system_programs_run_from_their_full_path() {
        powershell("if ((Get-Service -Name Audiosrv).Name -ne 'Audiosrv') { exit 1 }").unwrap();
        assert!(powershell("exit 3").is_err());
        let dir = std::env::temp_dir().join(format!("mixeur-droits-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        run(
            "icacls.exe",
            &[&dir.to_string_lossy(), "/grant", "*S-1-5-19:(OI)(CI)M", "/Q"],
        )
        .unwrap();
        assert!(!is_redirected(&dir).unwrap());
        // Une jonction se crée sans droits admin : elle doit être repérée.
        let link = dir.with_extension("lien");
        run(
            "cmd.exe",
            &["/d", "/c", "mklink", "/J", &link.to_string_lossy(), &dir.to_string_lossy()],
        )
        .unwrap();
        assert!(is_redirected(&link).unwrap());
        std::fs::remove_dir(&link).unwrap();
        std::fs::remove_dir(&dir).unwrap();
    }

    /// Lecture seule, sans admin : liste les périphériques et l'état de l'APO.
    /// `cargo test -p mixeur endpoints -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn endpoints_are_listed() {
        let eps = list_endpoints();
        for e in &eps {
            println!("{:?} {} [{}] apo={}", e.flow, e.name, e.guid, e.installed);
        }
        assert!(eps.iter().any(|e| e.flow == Flow::Render));
    }
}

/// Chemin de la DLL compilée, à côté de mixeur.exe.
pub fn built_dll() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("mixeur_apo.dll")))
        .unwrap_or_else(|| PathBuf::from("mixeur_apo.dll"))
}

/// La DLL installée dans Program Files diffère de celle qu'on vient de compiler :
/// il faut la réinstaller (Mettre à jour) pour profiter des nouveautés.
pub fn apo_update_available() -> bool {
    match (std::fs::read(installed_dll()), std::fs::read(built_dll())) {
        (Ok(a), Ok(b)) => a != b,
        _ => false,
    }
}
