//! Capturer le son d'une appli précise (Spotify, un jeu, YouTube…) pour l'envoyer dans le micro.
//!
//! Windows sait capturer le son d'un seul processus (et de ses enfants) depuis Windows 10 2004 :
//! la "capture loopback par processus". On peut aussi faire l'inverse : tout le son du PC
//! **sauf** un processus — on exclut Mixeur lui-même, sinon le retour de ton micro dans le
//! casque repartirait dans le micro (boucle infinie).

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use ringbuf::HeapProd;
use ringbuf::traits::Producer;
use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::*;
use windows::Win32::Media::Multimedia::WAVE_FORMAT_IEEE_FLOAT;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{
    BLOB, CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, IAgileObject,
    IAgileObject_Impl,
};
use windows::Win32::System::Threading::{
    CreateEventW, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW, WaitForSingleObject,
};
use windows::Win32::System::Variant::VT_BLOB;
use windows::core::{HRESULT, IUnknown, Interface, PWSTR, Ref, implement};

use crate::lang::tr;
use crate::soundboard::RATE;

/// Une appli qui a une session audio ouverte.
#[derive(Clone, Debug, PartialEq)]
pub struct AudioApp {
    pub pid: u32,
    /// Nom de l'exécutable sans extension ("Spotify", "chrome"…), sert d'identifiant.
    pub exe: String,
    /// Joue du son en ce moment.
    pub active: bool,
}

pub fn com_init() {
    // Déjà initialisé (autrement) sur ce thread : sans importance, COM est utilisable.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
}

pub fn process_exe(pid: u32) -> Option<String> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok =
            QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(h);
        ok.ok()?;
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        Path::new(&path)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
    }
}

/// Le nom d'une appli tel qu'on le lit : "FortniteClient-Win64-Shipping" → "Fortnite".
pub fn app_name(exe: &str) -> String {
    // "FiveM_b3258_GTAProcess" : le numéro change selon le serveur.
    if exe.starts_with("FiveM_") {
        return "FiveM".into();
    }
    let mut n = exe;
    for suffix in ["-Win64-Shipping", "-WinGDK-Shipping", "-Win64", "Client"] {
        n = n.strip_suffix(suffix).filter(|s| !s.is_empty()).unwrap_or(n);
    }
    let mut c = n.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

/// Les applis qui ont ouvert du son sur une sortie (hors sons système et hors Mixeur).
pub fn list_audio_apps() -> Vec<AudioApp> {
    com_init();
    let own = std::process::id();
    let mut apps: Vec<AudioApp> = Vec::new();
    let res: Result<()> = (|| unsafe {
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let devices = en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
        for i in 0..devices.GetCount()? {
            let Ok(dev) = devices.Item(i) else { continue };
            let Ok(mgr) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else {
                continue;
            };
            let Ok(sessions) = mgr.GetSessionEnumerator() else {
                continue;
            };
            for j in 0..sessions.GetCount().unwrap_or(0) {
                let Ok(ctl) = sessions.GetSession(j) else {
                    continue;
                };
                let Ok(ctl2) = ctl.cast::<IAudioSessionControl2>() else {
                    continue;
                };
                if ctl2.IsSystemSoundsSession() == windows::Win32::Foundation::S_OK {
                    continue;
                }
                let Ok(pid) = ctl2.GetProcessId() else {
                    continue;
                };
                if pid == 0 || pid == own {
                    continue;
                }
                let active = ctl.GetState().is_ok_and(|s| s == AudioSessionStateActive);
                if let Some(a) = apps.iter_mut().find(|a| a.pid == pid) {
                    a.active |= active;
                    continue;
                }
                if let Some(exe) = process_exe(pid) {
                    apps.push(AudioApp { pid, exe, active });
                }
            }
        }
        Ok(())
    })();
    let _ = res;
    apps.sort_by(|a, b| a.exe.to_lowercase().cmp(&b.exe.to_lowercase()));
    apps
}

// ───────────────────────── capture ─────────────────────────

#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
struct Activated {
    done: Mutex<Option<mpsc::Sender<()>>>,
}

// "Agile" : Windows peut nous rappeler depuis n'importe quel thread.
impl IAgileObject_Impl for Activated_Impl {}

impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
    fn ActivateCompleted(
        &self,
        _op: Ref<IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        if let Some(tx) = self.done.lock().ok().and_then(|mut d| d.take()) {
            let _ = tx.send(());
        }
        Ok(())
    }
}

fn activate(pid: u32, include: bool) -> Result<IAudioClient> {
    let params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: if include {
                    PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE
                } else {
                    PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE
                },
            },
        },
    };
    // PROPVARIANT de type BLOB qui pointe sur `params`. ManuallyDrop : le Drop de windows-rs
    // appellerait PropVariantClear, qui libérerait `params`… posé sur la pile (tas corrompu).
    let mut pv = std::mem::ManuallyDrop::new(PROPVARIANT::default());
    unsafe {
        let inner = &mut *pv.Anonymous.Anonymous;
        inner.vt = VT_BLOB;
        inner.Anonymous.blob = BLOB {
            cbSize: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
            pBlobData: &params as *const _ as *mut u8,
        };
    }
    let (tx, rx) = mpsc::channel();
    let handler: IActivateAudioInterfaceCompletionHandler = Activated {
        done: Mutex::new(Some(tx)),
    }
    .into();
    unsafe {
        let op = ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&*pv),
            &handler,
        )
        .context("ActivateAudioInterfaceAsync")?;
        rx.recv_timeout(Duration::from_secs(5))
            .map_err(|_| anyhow!(tr("Windows n'a pas répondu")))?;
        let mut hr = HRESULT(0);
        let mut unk: Option<IUnknown> = None;
        op.GetActivateResult(&mut hr, &mut unk)?;
        hr.ok().context(tr("capture refusée par Windows"))?;
        Ok(unk.ok_or_else(|| anyhow!(tr("pas d'interface")))?.cast()?)
    }
}

/// Une capture en cours, dans son propre thread. S'arrête toute seule (Drop).
pub struct Capture {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    pub error: Arc<Mutex<Option<String>>>,
}

impl Capture {
    /// `include` : seulement ce processus (et ses enfants) ; sinon tout **sauf** lui.
    pub fn start(pid: u32, include: bool, prod: HeapProd<[f32; 2]>) -> Capture {
        let stop = Arc::new(AtomicBool::new(false));
        let error = Arc::new(Mutex::new(None));
        let (s, e) = (stop.clone(), error.clone());
        let thread = std::thread::Builder::new()
            .name(format!("loopback-{pid}"))
            .spawn(move || {
                if let Err(err) = run(pid, include, prod, &s)
                    && let Ok(mut slot) = e.lock()
                {
                    *slot = Some(format!("{err:#}"));
                }
            })
            .ok();
        Capture {
            stop,
            thread,
            error,
        }
    }

    pub fn failed(&self) -> Option<String> {
        self.error.lock().ok().and_then(|e| e.clone())
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn run(pid: u32, include: bool, mut prod: HeapProd<[f32; 2]>, stop: &AtomicBool) -> Result<()> {
    com_init();
    let client = activate(pid, include)?;
    let fmt = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT as u16,
        nChannels: 2,
        nSamplesPerSec: RATE,
        nAvgBytesPerSec: RATE * 8,
        nBlockAlign: 8,
        wBitsPerSample: 32,
        cbSize: 0,
    };
    unsafe {
        client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK
                    | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                200_000, // 20 ms
                0,
                &fmt,
                None,
            )
            .context("Initialize")?;
        let event = CreateEventW(None, false, false, None)?;
        client.SetEventHandle(event)?;
        let cap: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        let silence = [[0.0f32; 2]; 1024];
        while !stop.load(Ordering::Relaxed) {
            if WaitForSingleObject(event, 100) != WAIT_OBJECT_0 {
                continue;
            }
            while cap.GetNextPacketSize()? > 0 {
                let mut data = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                cap.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                let n = frames as usize;
                if flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data.is_null() {
                    let mut left = n;
                    while left > 0 {
                        let k = left.min(silence.len());
                        prod.push_slice(&silence[..k]);
                        left -= k;
                    }
                } else {
                    let s = std::slice::from_raw_parts(data as *const [f32; 2], n);
                    prod.push_slice(s);
                }
                cap.ReleaseBuffer(frames)?;
            }
        }
        let _ = client.Stop();
        let _ = CloseHandle(event);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_names_are_readable() {
        assert_eq!(app_name("FortniteClient-Win64-Shipping"), "Fortnite");
        assert_eq!(app_name("chrome"), "Chrome");
        assert_eq!(app_name("Client"), "Client");
    }

    /// `cargo test -p mixeur loopback -- --ignored --nocapture` (lance un son avant).
    #[test]
    #[ignore]
    fn lists_apps_and_captures_everything() {
        for a in list_audio_apps() {
            println!(
                "{:>6}  {}  {}",
                a.pid,
                a.exe,
                if a.active { "(joue)" } else { "" }
            );
        }
        let (prod, mut cons) = ringbuf::HeapRb::<[f32; 2]>::new(96_000).split();
        let cap = Capture::start(std::process::id(), false, prod);
        std::thread::sleep(Duration::from_millis(1500));
        use ringbuf::traits::{Consumer, Observer, Split};
        let n = cons.occupied_len();
        let peak = cons.pop_iter().fold(0f32, |m, f| m.max(f[0].abs()));
        println!(
            "trames capturées : {n}, crête {peak:.3}, erreur {:?}",
            cap.failed()
        );
        assert!(cap.failed().is_none());
        assert!(n > 40_000, "trop peu de trames : {n}");
    }
}
