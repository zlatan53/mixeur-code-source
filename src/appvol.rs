//! Le volume de chaque appli, et la musique qui baisse quand quelqu'un parle.
//!
//! - **Volume** : celui du mélangeur de Windows (`ISimpleAudioVolume`). C'est Windows qui s'en
//!   souvient, donc rien à enregistrer, et les deux affichent toujours la même chose.
//! - **Baisse automatique** : sur les volumes par canal (`IChannelAudioVolume`), qui se
//!   multiplient avec le premier. Le curseur de l'appli ne bouge pas, et on peut le régler
//!   même pendant que la musique est baissée.
//!
//! Tout vit dans un fil à part : l'interface ne tourne pas quand Mixeur est caché.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree};
use windows::core::Interface;

use crate::loopback;

/// "Quand ça parle sur Discord, baisse Spotify."
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DuckConfig {
    pub on: bool,
    /// Les applis où on parle (nom de l'exécutable, sans extension).
    pub voice: Vec<String>,
    /// Celles qui baissent.
    pub music: Vec<String>,
    /// Ce qui reste de leur volume pendant ce temps (0..1).
    pub low: f32,
}

impl Default for DuckConfig {
    fn default() -> Self {
        DuckConfig {
            on: false,
            voice: vec!["Discord".into()],
            music: vec!["Spotify".into()],
            low: 0.25,
        }
    }
}

fn has(list: &[String], exe: &str) -> bool {
    list.iter().any(|e| e.eq_ignore_ascii_case(exe))
}

impl DuckConfig {
    pub fn is_voice(&self, exe: &str) -> bool {
        has(&self.voice, exe)
    }

    /// Une appli où on parle ne se baisse jamais elle-même.
    pub fn is_music(&self, exe: &str) -> bool {
        has(&self.music, exe) && !self.is_voice(exe)
    }

    /// Ajoute ou retire une appli d'une des deux listes (elle n'est jamais dans les deux).
    pub fn toggle(&mut self, exe: &str, voice: bool) {
        let (list, other) = if voice {
            (&mut self.voice, &mut self.music)
        } else {
            (&mut self.music, &mut self.voice)
        };
        if has(list, exe) {
            list.retain(|e| !e.eq_ignore_ascii_case(exe));
        } else {
            list.push(exe.into());
            other.retain(|e| !e.eq_ignore_ascii_case(exe));
        }
    }
}

/// Une appli qui a du son ouvert (toutes ses sessions réunies).
#[derive(Clone, Debug, PartialEq)]
pub struct AppVolume {
    pub exe: String,
    /// 0..1, comme dans le mélangeur de Windows.
    pub volume: f32,
    pub muted: bool,
    /// Joue du son en ce moment.
    pub active: bool,
}

enum Order {
    Volume(String, f32),
    Mute(String, bool),
}

#[derive(Default)]
struct Shared {
    apps: Mutex<Vec<AppVolume>>,
    orders: Mutex<Vec<Order>>,
    duck: Mutex<DuckConfig>,
    /// La musique est baissée en ce moment.
    ducking: AtomicBool,
    /// L'interface affiche la liste.
    watched: AtomicBool,
    stop: AtomicBool,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub struct AppVolumes {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl AppVolumes {
    pub fn start(duck: DuckConfig) -> AppVolumes {
        let shared = Arc::new(Shared {
            duck: Mutex::new(duck),
            ..Default::default()
        });
        // (Debug : de fausses applis pour les captures d'écran, sans toucher aux vraies.)
        if crate::system::demo() {
            for (exe, volume, active) in [
                ("chrome", 0.8, false),
                ("Discord", 1.0, true),
                ("FiveM_GTAProcess", 0.55, true),
                ("Spotify", 0.35, true),
            ] {
                merge(&mut lock(&shared.apps), exe, volume, false, active);
            }
            shared.ducking.store(true, Ordering::Relaxed);
            return AppVolumes {
                shared,
                thread: None,
            };
        }
        let s = shared.clone();
        let thread = std::thread::Builder::new()
            .name("app-volume".into())
            .spawn(move || run(&s))
            .ok();
        AppVolumes { shared, thread }
    }

    fn wake(&self) {
        if let Some(t) = &self.thread {
            t.thread().unpark();
        }
    }

    /// Les applis et leur volume (à appeler à chaque image où on les affiche).
    pub fn apps(&self) -> Vec<AppVolume> {
        if !self.shared.watched.swap(true, Ordering::Relaxed) {
            self.wake();
        }
        lock(&self.shared.apps).clone()
    }

    pub fn set_volume(&self, exe: &str, volume: f32) {
        self.order(exe, Order::Volume(exe.into(), volume), |a| {
            (a.volume, a.muted) = (volume, false);
        });
    }

    pub fn set_muted(&self, exe: &str, muted: bool) {
        self.order(exe, Order::Mute(exe.into(), muted), |a| a.muted = muted);
    }

    /// Affiché tout de suite, appliqué par le fil juste après.
    fn order(&self, exe: &str, o: Order, show: impl Fn(&mut AppVolume)) {
        lock(&self.shared.orders).push(o);
        lock(&self.shared.apps)
            .iter_mut()
            .filter(|a| a.exe.eq_ignore_ascii_case(exe))
            .for_each(show);
        self.wake();
    }

    pub fn set_duck(&self, cfg: &DuckConfig) {
        let mut cur = lock(&self.shared.duck);
        if *cur != *cfg {
            *cur = cfg.clone();
            drop(cur);
            self.wake();
        }
    }

    pub fn ducking(&self) -> bool {
        self.shared.ducking.load(Ordering::Relaxed)
    }
}

impl Drop for AppVolumes {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        self.wake();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

// ───────────────────────── quand baisser ─────────────────────────

/// Niveau (crête) à partir duquel on considère que quelqu'un parle : -44 dB.
const SPEECH: f32 = 0.006;
/// Il faut l'entendre aussi longtemps : un petit clic ne baisse pas la musique.
const CONFIRM: f32 = 0.08;
/// La musique reste baissée entre deux phrases.
const HOLD: f32 = 0.9;

/// Décide du volume de la musique (1 = normal) à partir du niveau des voix.
struct Ducker {
    heard: f32,
    quiet: f32,
    speaking: bool,
    factor: f32,
}

impl Ducker {
    fn new() -> Ducker {
        Ducker {
            heard: 0.0,
            quiet: 0.0,
            speaking: false,
            factor: 1.0,
        }
    }

    /// `dt` secondes ont passé, la voix la plus forte est à `level`. `low` : volume baissé.
    fn tick(&mut self, dt: f32, level: f32, low: f32) -> f32 {
        if level > SPEECH {
            self.heard += dt;
            self.quiet = 0.0;
            self.speaking |= self.heard >= CONFIRM;
        } else {
            self.heard = 0.0;
            self.quiet += dt;
            self.speaking &= self.quiet < HOLD;
        }
        // Baisse vite (on ne rate pas le début de la phrase), remonte en douceur.
        let (goal, time) = if self.speaking { (low, 0.07) } else { (1.0, 0.35) };
        self.factor += (goal - self.factor) * (1.0 - (-dt / time).exp());
        if (self.factor - goal).abs() < 0.004 {
            self.factor = goal;
        }
        self.factor
    }

    fn moving(&self, low: f32) -> bool {
        self.factor != if self.speaking { low } else { 1.0 }
    }
}

// ───────────────────────── les sessions de Windows ─────────────────────────

struct Session {
    /// Identifiant unique donné par Windows.
    key: String,
    exe: String,
    control: IAudioSessionControl,
    volume: ISimpleAudioVolume,
    channels: IChannelAudioVolume,
    meter: IAudioMeterInformation,
    /// Volumes par canal d'avant la baisse (présent seulement pendant qu'elle dure).
    base: Option<Vec<f32>>,
}

impl Session {
    fn active(&self) -> bool {
        unsafe { self.control.GetState() }.is_ok_and(|s| s == AudioSessionStateActive)
    }

    fn channel_volumes(&self) -> Option<Vec<f32>> {
        unsafe {
            let mut v = vec![1.0; self.channels.GetChannelCount().ok()? as usize];
            self.channels.GetAllVolumes(&mut v).ok()?;
            Some(v)
        }
    }

    fn set_channels(&self, v: &[f32]) {
        unsafe {
            let _ = self.channels.SetAllVolumes(v, std::ptr::null());
        }
    }

    /// Baisse la session (1 = comme avant).
    fn duck(&mut self, factor: f32) {
        if factor >= 1.0 {
            if let Some(b) = self.base.take() {
                self.set_channels(&b);
            }
            return;
        }
        if self.base.is_none() {
            self.base = self.channel_volumes();
        }
        if let Some(b) = &self.base {
            let v: Vec<f32> = b.iter().map(|x| x * factor).collect();
            self.set_channels(&v);
        }
    }

    /// Mixeur a été coupé net pendant une baisse : tous les canaux sont restés bas, au même
    /// niveau (un réglage de balance, lui, les mettrait à des niveaux différents).
    fn undo_leftover(&self) {
        let Some(v) = self.channel_volumes() else { return };
        if is_leftover(&v) {
            self.set_channels(&vec![1.0; v.len()]);
        }
    }

    /// Le niveau de ce que l'appli joue. Windows le mesure avant le volume de la session :
    /// baisser Discord n'empêche pas de l'entendre parler.
    fn level(&self) -> f32 {
        unsafe { self.meter.GetPeakValue() }.unwrap_or(0.0)
    }
}

fn is_leftover(v: &[f32]) -> bool {
    v.first()
        .is_some_and(|f| *f < 0.999 && v.iter().all(|x| (x - f).abs() < 1e-3))
}

/// Les sessions de toutes les sorties, sauf Mixeur et les sons de Windows.
fn scan() -> Vec<Session> {
    let own = std::process::id();
    let mut out = Vec::new();
    let _ = (|| -> windows::core::Result<()> {
        unsafe {
            let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let devices = en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
            for i in 0..devices.GetCount()? {
                let list = devices
                    .Item(i)
                    .and_then(|d| d.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None))
                    .and_then(|m| m.GetSessionEnumerator());
                let Ok(list) = list else { continue };
                for j in 0..list.GetCount().unwrap_or(0) {
                    if let Ok(control) = list.GetSession(j)
                        && let Ok(Some(s)) = open(control, own)
                    {
                        out.push(s);
                    }
                }
            }
        }
        Ok(())
    })();
    out
}

fn open(control: IAudioSessionControl, own: u32) -> windows::core::Result<Option<Session>> {
    unsafe {
        let c2: IAudioSessionControl2 = control.cast()?;
        let pid = c2.GetProcessId()?;
        if pid == 0
            || pid == own
            || c2.IsSystemSoundsSession() == windows::Win32::Foundation::S_OK
            || control.GetState()? == AudioSessionStateExpired
        {
            return Ok(None);
        }
        let Some(exe) = loopback::process_exe(pid) else {
            return Ok(None);
        };
        let id = c2.GetSessionInstanceIdentifier()?;
        let key = id.to_string().unwrap_or_default();
        CoTaskMemFree(Some(id.0 as _));
        Ok(Some(Session {
            key,
            exe,
            volume: control.cast()?,
            channels: control.cast()?,
            meter: control.cast()?,
            control,
            base: None,
        }))
    }
}

/// Remplace la liste, en gardant ce qu'on sait des sessions toujours là (leur volume d'avant
/// la baisse).
fn refresh(known: &mut Vec<Session>, mut new: Vec<Session>) {
    for n in &mut new {
        if let Some(old) = known.iter_mut().find(|k| k.key == n.key) {
            n.base = old.base.take();
        }
    }
    *known = new;
}

fn summary(sessions: &[Session]) -> Vec<AppVolume> {
    let mut out: Vec<AppVolume> = Vec::new();
    for s in sessions {
        let (volume, muted) = unsafe {
            (
                s.volume.GetMasterVolume().unwrap_or(1.0),
                s.volume.GetMute().is_ok_and(|m| m.as_bool()),
            )
        };
        merge(&mut out, &s.exe, volume, muted, s.active());
    }
    out.sort_by_key(|a| a.exe.to_lowercase());
    out
}

/// Une appli peut avoir plusieurs sessions : on montre le volume de celle qui joue.
fn merge(out: &mut Vec<AppVolume>, exe: &str, volume: f32, muted: bool, active: bool) {
    match out.iter_mut().find(|a| a.exe.eq_ignore_ascii_case(exe)) {
        Some(a) => {
            if active && !a.active {
                (a.volume, a.muted, a.active) = (volume, muted, true);
            }
        }
        None => out.push(AppVolume {
            exe: exe.into(),
            volume,
            muted,
            active,
        }),
    }
}

// ───────────────────────── le fil ─────────────────────────

fn run(s: &Shared) {
    loopback::com_init();
    let mut sessions = scan();
    for x in &sessions {
        x.undo_leftover();
    }
    let mut scanned = Instant::now();
    let mut shown = false;
    let mut ducker = Ducker::new();
    let mut last = Instant::now();
    while !s.stop.load(Ordering::Relaxed) {
        let cfg = lock(&s.duck).clone();
        let orders = std::mem::take(&mut *lock(&s.orders));
        let watched = s.watched.swap(false, Ordering::Relaxed);

        // Les applis vont et viennent : on refait la liste chaque seconde, si elle sert.
        let useful = watched || cfg.on || !orders.is_empty();
        if useful && scanned.elapsed() > Duration::from_secs(1) {
            refresh(&mut sessions, scan());
            scanned = Instant::now();
            shown = false;
        }

        for o in &orders {
            let (Order::Volume(exe, _) | Order::Mute(exe, _)) = o;
            for x in sessions.iter().filter(|x| x.exe.eq_ignore_ascii_case(exe)) {
                unsafe {
                    let _ = match o {
                        Order::Volume(_, v) => x
                            .volume
                            .SetMasterVolume(v.clamp(0.0, 1.0), std::ptr::null())
                            .and_then(|_| x.volume.SetMute(false, std::ptr::null())),
                        Order::Mute(_, m) => x.volume.SetMute(*m, std::ptr::null()),
                    };
                }
            }
            shown = false;
        }

        // Pas plus de 100 ms d'un coup : après une pause, on ne saute pas une étape.
        let dt = last.elapsed().as_secs_f32().min(0.1);
        last = Instant::now();
        let low = cfg.low.clamp(0.0, 1.0);
        let voices = sessions
            .iter()
            .filter(|x| cfg.on && cfg.is_voice(&x.exe) && x.active());
        let level = voices.map(Session::level).reduce(f32::max);
        let factor = if cfg.on {
            ducker.tick(dt, level.unwrap_or(0.0), low)
        } else {
            ducker = Ducker::new();
            1.0
        };
        for x in &mut sessions {
            x.duck(if cfg.is_music(&x.exe) { factor } else { 1.0 });
        }
        s.ducking.store(ducker.speaking, Ordering::Relaxed);

        if watched && !shown {
            let list = summary(&sessions);
            // Un ordre arrivé entre-temps est déjà affiché : on ne revient pas en arrière.
            if lock(&s.orders).is_empty() {
                *lock(&s.apps) = list;
                shown = true;
            }
        }

        let nap = if cfg.on && (ducker.moving(low) || ducker.speaking) {
            20
        } else if level.is_some() {
            40 // en vocal, personne ne parle
        } else if useful {
            300
        } else {
            2000
        };
        std::thread::park_timeout(Duration::from_millis(nap));
    }
    for x in &mut sessions {
        x.duck(1.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOW: f32 = 0.25;

    /// Fait passer `secs` secondes à ce niveau de voix.
    fn pass(d: &mut Ducker, secs: f32, level: f32) -> f32 {
        let mut f = d.factor;
        for _ in 0..(secs / 0.02).round() as usize {
            f = d.tick(0.02, level, LOW);
        }
        f
    }

    #[test]
    fn music_dips_while_someone_speaks_and_comes_back() {
        let mut d = Ducker::new();
        assert_eq!(pass(&mut d, 1.0, 0.0), 1.0);
        assert!(pass(&mut d, 0.4, 0.2) < 0.3, "baisse en moins d'une demi-seconde");
        assert_eq!(pass(&mut d, 1.0, 0.2), LOW);
        assert_eq!(pass(&mut d, 0.6, 0.0), LOW, "reste bas entre deux phrases");
        assert_eq!(pass(&mut d, 3.0, 0.0), 1.0, "puis revient exactement au volume d'avant");
        assert!(!d.moving(LOW));
    }

    #[test]
    fn a_click_does_not_dip_the_music() {
        let mut d = Ducker::new();
        assert_eq!(pass(&mut d, 0.06, 0.5), 1.0);
        assert_eq!(pass(&mut d, 1.0, 0.0), 1.0);
    }

    #[test]
    fn an_app_is_never_in_both_lists() {
        let mut c = DuckConfig::default();
        c.toggle("spotify", true);
        assert!(c.is_voice("Spotify") && !c.is_music("Spotify"));
        c.toggle("Spotify", false);
        assert!(c.is_music("spotify") && !c.is_voice("spotify"));
        c.toggle("SPOTIFY", false);
        assert!(!c.is_music("Spotify"));
    }

    #[test]
    fn leftovers_are_told_apart_from_a_balance() {
        assert!(is_leftover(&[0.25, 0.25]));
        assert!(!is_leftover(&[1.0, 1.0]));
        assert!(!is_leftover(&[0.4, 1.0]));
        assert!(!is_leftover(&[]));
    }

    #[test]
    fn the_playing_session_gives_the_volume() {
        let mut v = Vec::new();
        merge(&mut v, "chrome", 1.0, false, false);
        merge(&mut v, "Chrome", 0.3, false, true);
        merge(&mut v, "chrome", 0.9, true, true);
        assert_eq!(v.len(), 1);
        assert_eq!((v[0].volume, v[0].muted, v[0].active), (0.3, false, true));
    }

    /// Un son aigu, trop faible et trop haut pour être entendu (18,5 kHz à -40 dB).
    fn play_tone(secs: f32) {
        use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
        let dev = cpal::default_host().default_output_device().unwrap();
        let cfg = dev.default_output_config().unwrap().config();
        let (ch, rate) = (cfg.channels as usize, cfg.sample_rate as f32);
        let mut n = 0u64;
        let s = dev
            .build_output_stream(
                cfg,
                move |out: &mut [f32], _: &_| {
                    for f in out.chunks_exact_mut(ch) {
                        let t = n as f32 / rate;
                        f.fill((std::f32::consts::TAU * 18_500.0 * t).sin() * 0.01);
                        n += 1;
                    }
                },
                |_| {},
                None,
            )
            .unwrap();
        s.play().unwrap();
        std::thread::sleep(Duration::from_secs_f32(secs));
    }

    /// Avec le vrai Windows : un programme "parle", l'autre baisse, puis remonte.
    /// `cargo test -p mixeur real_windows_volumes -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn real_windows_volumes() {
        if let Ok(secs) = std::env::var("MIXEUR_TEST_TONE") {
            return play_tone(secs.parse().unwrap());
        }
        let dir = std::env::temp_dir();
        let run = |name: &str, secs: &str| {
            let exe = dir.join(format!("{name}.exe"));
            std::fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
            std::process::Command::new(exe)
                .args(["real_windows_volumes", "--ignored"])
                .env("MIXEUR_TEST_TONE", secs)
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap()
        };
        let mut music = run("mixeur_essai_musique", "14");
        std::thread::sleep(Duration::from_millis(1500));

        loopback::com_init();
        let state = || {
            let all = scan();
            let m = all.iter().find(|s| s.exe == "mixeur_essai_musique").expect("session");
            let peak = (0..20).map(|_| {
                std::thread::sleep(Duration::from_millis(10));
                unsafe { m.meter.GetPeakValue() }.unwrap()
            });
            (
                unsafe { m.volume.GetMasterVolume() }.unwrap(),
                unsafe { m.volume.GetMute() }.unwrap().as_bool(),
                m.channel_volumes().unwrap()[0],
                peak.fold(0.0, f32::max),
            )
        };
        let wait = |ms| std::thread::sleep(Duration::from_millis(ms));
        println!("au départ         {:?}", state());
        let v = AppVolumes::start(DuckConfig {
            on: true,
            voice: vec!["mixeur_essai_voix".into()],
            music: vec!["mixeur_essai_musique".into()],
            low: 0.25,
        });
        v.apps();
        wait(500);
        assert!(v.apps().iter().any(|a| a.exe == "mixeur_essai_musique" && a.active));
        v.set_volume("mixeur_essai_musique", 0.5);
        wait(300);
        let s = state();
        println!("curseur à 50 %    {s:?}");
        assert_eq!((s.0, s.2), (0.5, 1.0));
        assert!(s.3 > 0.009, "le niveau est mesuré avant le volume");

        let mut voice = run("mixeur_essai_voix", "3");
        wait(2600);
        let s = state();
        println!("quelqu'un parle   {s:?}");
        assert!(v.ducking());
        assert_eq!(s.0, 0.5, "le curseur ne bouge pas");
        assert!((s.2 - 0.25).abs() < 0.01);
        let _ = voice.wait();
        wait(3200);
        let s = state();
        println!("plus personne     {s:?}");
        assert_eq!((s.0, s.2), (0.5, 1.0));

        v.set_muted("mixeur_essai_musique", true);
        wait(300);
        assert!(state().1);
        v.set_volume("mixeur_essai_musique", 1.0);
        wait(300);
        let s = state();
        println!("remis à 100 %     {s:?}");
        assert_eq!((s.0, s.1), (1.0, false));
        drop(v);
        let _ = music.wait();
        for n in ["mixeur_essai_voix", "mixeur_essai_musique"] {
            let _ = std::fs::remove_file(dir.join(format!("{n}.exe")));
        }
    }

    /// Le micro par défaut de Windows est-il reconnu comme branché sur Mixeur ? (lecture seule)
    #[test]
    #[ignore]
    fn real_default_mic() {
        use cpal::traits::{DeviceTrait, HostTrait};
        let id = cpal::default_host().default_input_device().unwrap().id().unwrap().to_string();
        for e in crate::system::list_endpoints() {
            println!(
                "{:?} {} branché={} par défaut={} mémoire partagée={}",
                e.flow,
                e.name,
                e.installed,
                id.ends_with(&e.guid),
                crate::system::ApoLink::open(&e.guid).is_ok()
            );
        }
    }
}
