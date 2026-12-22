//! L'égaliseur par application : quelle appli reçoit quelle courbe.
//!
//! L'APO voit des flux anonymes, chacun avec son niveau milliseconde par milliseconde
//! (`mixeur_dsp::streams`). Windows, lui, donne le niveau de chaque appli nommée. Un fil
//! reconnaît le flux d'une appli en comparant les deux pendant une seconde, puis dépose sa courbe.
//!
//! Tant qu'il y a des règles, l'EQ de la sortie passe lui aussi par les flux (pour les applis
//! sans règle) : sinon Spotify aurait sa courbe **plus** celle du casque. Tout ça vit dans un
//! fil à part car l'interface ne tourne pas quand Mixeur est caché, et c'est justement là qu'on
//! lance un jeu. En quittant, le fil remet l'EQ de la sortie comme avant.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use mixeur_dsp::NB_BANDS;
use mixeur_dsp::biquad::BandSettings;
use mixeur_dsp::streams::{Curve, NB_SLOTS, Slot, StreamsBlock};
use serde::{Deserialize, Serialize};
use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use windows::core::Interface;

use crate::loopback::{self, AudioApp};
use crate::presets;
use crate::system::{ApoLink, StreamsLink};

/// "Spotify → Hi-Fi".
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AppRule {
    /// Nom de l'exécutable, sans extension.
    pub exe: String,
    /// Nom du préréglage, pour l'affichage.
    pub preset: String,
    pub bands: [BandSettings; NB_BANDS],
}

impl AppRule {
    fn curve(&self) -> Curve {
        Curve {
            gain_db: -presets::peak_boost_db(&self.bands, 48_000.0),
            bands: self.bands,
        }
    }
}

/// Une sortie traitée par Mixeur, et son réglage dans la console.
#[derive(Clone, Debug, PartialEq)]
pub struct Output {
    pub guid: String,
    pub eq_on: bool,
    pub bands: [BandSettings; NB_BANDS],
    pub fader_db: f32,
    pub trim_db: f32,
}

impl Output {
    fn curve(&self) -> Curve {
        if self.eq_on {
            Curve {
                gain_db: -self.trim_db,
                bands: self.bands,
            }
        } else {
            Curve::neutral()
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AppState {
    /// L'appli ne joue rien.
    Quiet,
    /// Elle joue, on cherche son flux.
    Searching,
    Applied,
}

#[derive(Default)]
struct Shared {
    rules: Mutex<Vec<AppRule>>,
    outputs: Mutex<Vec<Output>>,
    /// Sorties où l'EQ se fait par application en ce moment.
    active: Mutex<Vec<String>>,
    /// Applis dont le flux est reconnu et réglé.
    applied: Mutex<Vec<String>>,
    seen: Mutex<Vec<AudioApp>>,
    /// L'interface affiche la liste : on tient `seen` à jour.
    watched: AtomicBool,
    stop: AtomicBool,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Remplace la valeur si elle a changé.
fn replace<T: PartialEq>(m: &Mutex<T>, v: T) -> bool {
    let mut cur = lock(m);
    let changed = *cur != v;
    if changed {
        *cur = v;
    }
    changed
}

pub struct AppEq {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl AppEq {
    pub fn start(rules: Vec<AppRule>) -> AppEq {
        let shared = Arc::new(Shared {
            rules: Mutex::new(rules),
            ..Default::default()
        });
        let s = shared.clone();
        let thread = std::thread::Builder::new()
            .name("app-eq".into())
            .spawn(move || run(&s))
            .ok();
        AppEq { shared, thread }
    }

    fn wake(&self) {
        if let Some(t) = &self.thread {
            t.thread().unpark();
        }
    }

    pub fn set_rules(&self, rules: &[AppRule]) {
        if replace(&self.shared.rules, rules.to_vec()) {
            self.wake();
        }
    }

    pub fn set_outputs(&self, outputs: Vec<Output>) {
        if replace(&self.shared.outputs, outputs) {
            self.wake();
        }
    }

    /// L'EQ de cette sortie se fait dans les flux : celui de la sortie doit être coupé.
    pub fn is_active(&self, guid: &str) -> bool {
        lock(&self.shared.active).iter().any(|g| g == guid)
    }

    /// Les applis qui ont du son ouvert (à appeler à chaque image où on les affiche).
    pub fn seen(&self) -> Vec<AudioApp> {
        self.shared.watched.store(true, Ordering::Relaxed);
        lock(&self.shared.seen).clone()
    }

    pub fn state(&self, exe: &str, seen: &[AudioApp]) -> AppState {
        let same = |e: &str| e.eq_ignore_ascii_case(exe);
        if !seen.iter().any(|a| a.active && same(&a.exe)) {
            AppState::Quiet
        } else if lock(&self.shared.applied).iter().any(|e| same(e)) {
            AppState::Applied
        } else {
            AppState::Searching
        }
    }
}

impl Drop for AppEq {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        self.wake();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

// ───────────────────────── le fil ─────────────────────────

fn run(s: &Shared) {
    loopback::com_init();
    let mut devices: HashMap<String, Device> = HashMap::new();
    let mut last_seen: Option<Instant> = None;
    while !s.stop.load(Ordering::Relaxed) {
        let (rules, outputs) = (lock(&s.rules).clone(), lock(&s.outputs).clone());
        devices.retain(|g, d| {
            let keep = outputs.iter().any(|o| &o.guid == g);
            if !keep {
                d.set_active(s, false);
            }
            keep
        });
        let mut applied = Vec::new();
        for o in &outputs {
            let d = devices
                .entry(o.guid.clone())
                .or_insert_with(|| Device::new(o.clone()));
            d.output = o.clone();
            d.tick(s, &rules);
            applied.extend(d.applied(&rules));
        }
        replace(&s.applied, applied);

        if s.watched.swap(false, Ordering::Relaxed)
            && last_seen.is_none_or(|t| t.elapsed() > Duration::from_secs(1))
        {
            replace(&s.seen, loopback::list_audio_apps());
            last_seen = Some(Instant::now());
        }
        // Sans règle, il n'y a rien à surveiller.
        std::thread::park_timeout(Duration::from_millis(if rules.is_empty() {
            1000
        } else {
            200
        }));
    }
    for d in devices.values_mut() {
        d.set_active(s, false);
    }
}

/// Ce qu'on sait du flux qui occupe une case.
#[derive(Clone)]
struct Known {
    id: u32,
    beat: u32,
    /// L'appli reconnue.
    exe: Option<String>,
    tries: u32,
    next_try: Instant,
}

struct Device {
    output: Output,
    efx: Option<ApoLink>,
    streams: Option<StreamsLink>,
    active: bool,
    slots: Vec<Known>,
    efx_beat: u32,
    /// L'effet de flux tourne vraiment (vu en marche, et pas disparu depuis).
    works: bool,
    missing: Option<Instant>,
}

impl Device {
    fn new(output: Output) -> Device {
        let now = Instant::now();
        Device {
            output,
            efx: None,
            streams: None,
            active: false,
            slots: vec![
                Known {
                    id: 0,
                    beat: 0,
                    exe: None,
                    tries: 0,
                    next_try: now,
                };
                NB_SLOTS
            ],
            efx_beat: 0,
            works: false,
            missing: None,
        }
    }

    fn tick(&mut self, s: &Shared, rules: &[AppRule]) {
        if self.efx.is_none() {
            self.efx = ApoLink::open(&self.output.guid).ok();
        }
        if self.streams.is_none() {
            self.streams = StreamsLink::open(&self.output.guid).ok();
        }
        let Some(streams) = &self.streams else { return };
        let block = streams.block();
        let stream_runs = track_slots(block, &mut self.slots);

        // Garde-fou : du son passe par la sortie mais par aucun flux (Windows n'a pas chargé
        // l'effet, ou l'appli demande un son brut). On rend alors son EQ à la sortie.
        if let Some(efx) = &self.efx {
            let e = efx.block();
            let beat = e.heartbeat.load(Ordering::Relaxed);
            let sound = e
                .peak_in
                .iter()
                .any(|p| f32::from_bits(p.load(Ordering::Relaxed)) > 1e-4);
            if stream_runs {
                self.works = true;
                self.missing = None;
            } else if beat != self.efx_beat && sound {
                let since = *self.missing.get_or_insert_with(Instant::now);
                if since.elapsed() > Duration::from_millis(1500) {
                    self.works = false;
                }
            }
            self.efx_beat = beat;
        }

        self.set_active(s, self.works && !rules.is_empty());
        if !self.active {
            return;
        }
        let Some(streams) = &self.streams else { return };
        let block = streams.block();
        block.default.store(&self.output.curve());
        // D'abord ce qu'on sait déjà (une règle vient peut-être de changer)…
        apply(block, &self.slots, rules);
        // … puis les flux inconnus, ce qui peut prendre une seconde.
        if identify(block, &mut self.slots, rules, &self.output.guid, &s.stop) {
            apply(block, &self.slots, rules);
        }
    }

    /// Fait passer l'EQ de la sortie dans les flux, ou l'inverse.
    fn set_active(&mut self, s: &Shared, on: bool) {
        if on == self.active {
            return;
        }
        self.active = on;
        {
            // Annoncé avant : l'interface écrit aussi les réglages de la sortie.
            let mut a = lock(&s.active);
            a.retain(|g| *g != self.output.guid);
            if on {
                a.push(self.output.guid.clone());
            }
        }
        if let Some(l) = &self.streams {
            l.block().default.store(&self.output.curve());
            l.block().per_app.store(on as u32, Ordering::Release);
        }
        if let Some(l) = &self.efx {
            let mut v = l.block().settings();
            v.eq_on = self.output.eq_on && !on;
            v.gain_db = self.output.fader_db - if on { 0.0 } else { self.output.trim_db };
            l.block().apply(&v);
        }
    }

    fn applied(&self, rules: &[AppRule]) -> Vec<String> {
        if !self.active {
            return Vec::new();
        }
        self.slots
            .iter()
            .filter_map(|k| k.exe.clone())
            .filter(|e| rule_for(rules, e).is_some())
            .collect()
    }
}

fn rule_for<'a>(rules: &'a [AppRule], exe: &str) -> Option<&'a AppRule> {
    rules.iter().find(|r| r.exe.eq_ignore_ascii_case(exe))
}

/// Suit les cases : flux arrivés, partis. Retourne `true` si au moins un flux tourne.
fn track_slots(block: &StreamsBlock, known: &mut [Known]) -> bool {
    let mut runs = false;
    for (slot, k) in block.slots.iter().zip(known) {
        let id = if slot.owner.load(Ordering::Acquire) == 0 {
            0
        } else {
            slot.id.load(Ordering::Acquire)
        };
        if id != k.id {
            slot.has_own.store(0, Ordering::Relaxed);
            *k = Known {
                id,
                beat: slot.beat.load(Ordering::Relaxed),
                exe: None,
                tries: 0,
                next_try: Instant::now(),
            };
            continue;
        }
        let beat = slot.beat.load(Ordering::Relaxed);
        runs |= id != 0 && beat != k.beat;
        k.beat = beat;
    }
    runs
}

/// Dépose dans chaque case la courbe de son appli.
fn apply(block: &StreamsBlock, known: &[Known], rules: &[AppRule]) {
    for (slot, k) in block.slots.iter().zip(known) {
        // La case a changé de flux depuis : on verra au prochain passage.
        if k.id == 0 || slot.id.load(Ordering::Acquire) != k.id {
            continue;
        }
        let rule = k.exe.as_deref().and_then(|e| rule_for(rules, e));
        if let Some(r) = rule {
            slot.own.store(&r.curve());
        }
        slot.has_own.store(rule.is_some() as u32, Ordering::Release);
    }
}

/// Cherche à quelle appli appartient chaque flux inconnu. `true` si on en a reconnu un.
fn identify(
    block: &StreamsBlock,
    known: &mut [Known],
    rules: &[AppRule],
    guid: &str,
    stop: &AtomicBool,
) -> bool {
    let now = Instant::now();
    let audible = |slot: &Slot| {
        let p = slot.env_pos.load(Ordering::Acquire);
        (1..300).any(|d| slot.env_at(p.wrapping_sub(d)) > 1e-5)
    };
    let todo: Vec<usize> = (0..known.len())
        .filter(|&i| {
            let k = &known[i];
            k.id != 0 && k.exe.is_none() && now >= k.next_try && audible(&block.slots[i])
        })
        .collect();
    if todo.is_empty() {
        return false;
    }
    let mut list = sessions(guid).unwrap_or_default();
    list.retain(|s| s.active);
    // Aucune appli réglée ne joue : ces flux gardent la courbe de la sortie, inutile de mesurer.
    if !list.iter().any(|s| rule_for(rules, &s.exe).is_some()) {
        for i in todo {
            known[i].next_try = now + Duration::from_secs(2);
        }
        return false;
    }
    let found: Vec<Option<String>> = if let [only] = &list[..] {
        vec![Some(only.exe.clone()); todo.len()]
    } else {
        let slots: Vec<&Slot> = todo.iter().map(|&i| &block.slots[i]).collect();
        let exes: Vec<&str> = list.iter().map(|s| s.exe.as_str()).collect();
        measure(&slots, &list, stop)
            .iter()
            .map(|scores| pick(scores, &exes, |e| rule_for(rules, e).is_some()))
            .collect()
    };
    let mut any = false;
    for (i, exe) in todo.into_iter().zip(found) {
        let k = &mut known[i];
        // La case a pu changer de flux pendant la mesure.
        if block.slots[i].id.load(Ordering::Acquire) != k.id {
            continue;
        }
        any |= exe.is_some();
        k.exe = exe;
        // Son trop régulier ou trop de choses à la fois : on réessaie, de moins en moins souvent.
        k.tries += 1;
        k.next_try = Instant::now() + Duration::from_secs((1u64 << k.tries.min(4)).min(15));
    }
    any
}

/// Écoute une seconde. Pour chaque flux, sa ressemblance avec chaque session.
fn measure(slots: &[&Slot], list: &[Session], stop: &AtomicBool) -> Vec<Vec<f32>> {
    let start = Instant::now();
    let mut levels = vec![Vec::new(); list.len()];
    let mut times = vec![Vec::new(); slots.len()];
    while start.elapsed() < Duration::from_millis(1200) && !stop.load(Ordering::Relaxed) {
        for (t, s) in times.iter_mut().zip(slots) {
            t.push(s.env_pos.load(Ordering::Acquire));
        }
        for (l, s) in levels.iter_mut().zip(list) {
            l.push(unsafe { s.meter.GetPeakValue() }.unwrap_or(0.0));
        }
        std::thread::sleep(Duration::from_millis(4));
    }
    slots
        .iter()
        .zip(&times)
        .map(|(slot, t)| {
            let (first, last) = (t[0].wrapping_sub(HISTORY), t[t.len() - 1]);
            let env: Vec<f32> = (0..last.wrapping_sub(first).min(1900))
                .map(|k| slot.env_at(first.wrapping_add(k)))
                .collect();
            let at: Vec<u32> = t.iter().map(|p| p.wrapping_sub(first)).collect();
            levels.iter().map(|l| likeness(l, &at, &env, 100)).collect()
        })
        .collect()
}

/// Millisecondes lues avant le début de la mesure : la fenêtre de Windows plus le décalage.
const HISTORY: u32 = 250;

/// À quel point les niveaux `levels` d'une appli, relevés aux instants `at` (ms), suivent `env`,
/// le niveau d'un flux milliseconde par milliseconde. 1 = c'est lui.
///
/// Windows ne donne pas le niveau exact mais le maximum des ~90 dernières ms (mesuré), avec un
/// petit retard (ou une petite avance) : on essaie les fenêtres et les décalages voisins, et on garde le meilleur.
fn likeness(levels: &[f32], at: &[u32], env: &[f32], max_lag: i32) -> f32 {
    let mut best = 0f32;
    for window in [70usize, 80, 90, 100, 110] {
        // Maximum glissant, calculé une seule fois par fenêtre.
        let held: Vec<f32> = (0..env.len())
            .map(|i| {
                env[(i + 1).saturating_sub(window)..=i]
                    .iter()
                    .fold(0.0, |m, v| v.max(m))
            })
            .collect();
        for lag in (-60..=max_lag).step_by(4) {
            // Seulement les instants qu'on connaît des deux côtés.
            let (want, got): (Vec<f32>, Vec<f32>) = at
                .iter()
                .zip(levels)
                .filter_map(|(t, l)| Some((*held.get((*t as i32 - lag - 1) as usize)?, *l)))
                .unzip();
            if want.len() * 4 >= at.len() * 3 {
                best = best.max(correlation(&want, &got));
            }
        }
    }
    best
}

/// L'appli dont ce flux a l'empreinte, si elle se détache nettement des autres.
///
/// Un enregistreur (Medal, OBS…) qui capte un jeu affiche exactement le même niveau que lui :
/// à égalité, c'est l'appli qui a une règle (`ruled`), si elle est la seule.
fn pick(scores: &[f32], exes: &[&str], ruled: impl Fn(&str) -> bool) -> Option<String> {
    let (i, best) = scores
        .iter()
        .copied()
        .enumerate()
        .max_by(|a, b| a.1.total_cmp(&b.1))?;
    // Les noms des applis qui atteignent ce niveau de ressemblance, sans doublon (un navigateur
    // a plusieurs sessions).
    let above = |min: f32| {
        let mut names: Vec<&str> = Vec::new();
        for (s, e) in scores.iter().zip(exes) {
            if *s >= min && !names.iter().any(|n| n.eq_ignore_ascii_case(e)) {
                names.push(e);
            }
        }
        names
    };
    if best > 0.9 {
        let close = above(best - 0.08);
        if close.len() == 1 {
            return Some(exes[i].to_owned());
        }
        let mut with_rule = close.into_iter().filter(|e| ruled(e));
        return match (with_rule.next(), with_rule.next()) {
            (Some(only), None) => Some(only.to_owned()),
            _ => None,
        };
    }
    (best > 0.7 && above(best - 0.25).len() == 1).then(|| exes[i].to_owned())
}

/// Une appli qui a du son ouvert sur une sortie.
struct Session {
    #[cfg(test)]
    pid: u32,
    /// Vide si Windows refuse de donner son nom.
    exe: String,
    active: bool,
    meter: IAudioMeterInformation,
}

/// Toutes les sessions d'une sortie, Mixeur et sons système compris : ils ont aussi leurs flux.
fn sessions(endpoint_guid: &str) -> windows::core::Result<Vec<Session>> {
    let mut out = Vec::new();
    unsafe {
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let id = windows::core::HSTRING::from(format!("{{0.0.0.00000000}}.{endpoint_guid}"));
        let mgr: IAudioSessionManager2 = en.GetDevice(&id)?.Activate(CLSCTX_ALL, None)?;
        let list = mgr.GetSessionEnumerator()?;
        for i in 0..list.GetCount()? {
            let Ok(ctl) = list.GetSession(i) else { continue };
            let (Ok(c2), Ok(meter)) = (ctl.cast::<IAudioSessionControl2>(), ctl.cast()) else {
                continue;
            };
            let pid = c2.GetProcessId().unwrap_or(0);
            out.push(Session {
                #[cfg(test)]
                pid,
                exe: loopback::process_exe(pid).unwrap_or_default(),
                active: ctl.GetState().is_ok_and(|s| s == AudioSessionStateActive),
                meter,
            });
        }
    }
    Ok(out)
}

/// Ressemblance de deux suites de niveaux : 1 = montent et descendent pareil, 0 = rien à voir.
fn correlation(a: &[f32], b: &[f32]) -> f32 {
    let n = a.len().min(b.len());
    if n < 20 {
        return 0.0;
    }
    let mean = |v: &[f32]| v[..n].iter().sum::<f32>() / n as f32;
    let (ma, mb) = (mean(a), mean(b));
    let (mut ab, mut aa, mut bb) = (0f64, 0f64, 0f64);
    for i in 0..n {
        let (x, y) = ((a[i] - ma) as f64, (b[i] - mb) as f64);
        ab += x * y;
        aa += x * x;
        bb += y * y;
    }
    if aa <= 1e-18 || bb <= 1e-18 {
        return 0.0;
    }
    (ab / (aa * bb).sqrt()) as f32
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use std::time::{Duration, Instant};

    /// Niveau de test : change toutes les 40 ms, différemment pour chaque `seed`.
    fn level(seed: u32, ms: u64) -> f32 {
        let mut x = seed.wrapping_mul(0x9E37_79B9) ^ (ms / 40) as u32;
        for _ in 0..3 {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
        }
        // -90 dB : à -60 dB, on l'entendait comme un petit bip dans un casque silencieux.
        3.2e-5 * (0.15 + 0.85 * (x % 1000) as f32 / 1000.0)
    }

    fn play(seed: u32, secs: u64) {
        let dev = cpal::default_host().default_output_device().unwrap();
        let cfg = dev.default_output_config().unwrap().config();
        let (rate, ch) = (cfg.sample_rate as u64, cfg.channels as usize);
        let mut n = 0u64;
        let s = dev
            .build_output_stream(
                cfg,
                move |out: &mut [f32], _: &_| {
                    for f in out.chunks_exact_mut(ch) {
                        let v = level(seed, n * 1000 / rate);
                        f.fill(if n / 20 % 2 == 0 { v } else { -v });
                        n += 1;
                    }
                },
                |_| {},
                None,
            )
            .unwrap();
        s.play().unwrap();
        std::thread::sleep(Duration::from_secs(secs));
    }

    /// Deux programmes jouent en même temps un son inaudible (-90 dB) : leurs niveaux vus par
    /// Windows permettent-ils de les distinguer ?
    /// `cargo test -p mixeur session_levels -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn session_levels_identify_programs() {
        if let Ok(seed) = std::env::var("MIXEUR_TEST_SEED") {
            return play(seed.parse().unwrap(), 4);
        }
        let kids: Vec<_> = [11u32, 22]
            .map(|seed| {
                std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["session_levels", "--ignored"])
                    .env("MIXEUR_TEST_SEED", seed.to_string())
                    .stdout(std::process::Stdio::null())
                    .spawn()
                    .unwrap()
            })
            .into();
        std::thread::sleep(Duration::from_millis(1500));
        loopback::com_init();
        let id = cpal::default_host().default_output_device().unwrap().id().unwrap().to_string();
        let guid = id.rsplit('.').next().unwrap().to_string();
        let all = sessions(&guid).unwrap();
        let ours: Vec<_> = kids
            .iter()
            .map(|k| all.iter().find(|s| s.pid == k.id()).expect("session"))
            .collect();
        println!("{} sessions, dont actives : {}", all.len(), all.iter().filter(|s| s.active).count());
        let t0 = Instant::now();
        let (mut ts, mut lv) = (Vec::new(), [Vec::new(), Vec::new()]);
        while t0.elapsed() < Duration::from_millis(1200) {
            ts.push(t0.elapsed().as_millis() as u64);
            for (v, s) in lv.iter_mut().zip(&ours) {
                v.push(unsafe { s.meter.GetPeakValue() }.unwrap());
            }
            std::thread::sleep(Duration::from_millis(4));
        }
        println!("{} mesures", ts.len());
        let at: Vec<u32> = ts.iter().map(|t| *t as u32 + 3000).collect();
        for (i, seed) in [11u32, 22].iter().enumerate() {
            let env: Vec<f32> = (0..4300).map(|ms| level(*seed, ms)).collect();
            let scores = [0, 1].map(|j| likeness(&lv[j], &at, &env, 3000));
            println!("son {i} : ressemblance {scores:.3?}");
            assert_eq!(pick(&scores, &["a", "b"], |_| false).as_deref(), Some(["a", "b"][i]));
        }
        for mut k in kids {
            let _ = k.wait();
        }
    }

    fn noise(seed: u32, n: usize) -> Vec<f32> {
        (0..n).map(|ms| level(seed, ms as u64)).collect()
    }

    /// Ce que Windows afficherait pour une appli qui joue ces flux ensemble.
    fn session_level(envs: &[&Vec<f32>], at: &[u32]) -> Vec<f32> {
        at.iter()
            .map(|t| {
                let t = *t as usize - 12;
                (t - 90..t)
                    .map(|i| envs.iter().map(|e| e[i]).fold(0.0, f32::max))
                    .fold(0.0, f32::max)
                    * 0.4 // volume de l'appli dans le mélangeur
            })
            .collect()
    }

    #[test]
    fn matches_streams_to_the_right_app() {
        let (game, voice, music) = (noise(1, 1700), noise(2, 1700), noise(3, 1700));
        let at: Vec<u32> = (0..240).map(|k| 250 + k * 5).collect();
        // Le jeu a deux flux dans la même session ; la musique un seul ; une appli se tait.
        let quieter: Vec<f32> = voice.iter().map(|v| v * 0.3).collect();
        let apps = [
            session_level(&[&game, &quieter], &at),
            session_level(&[&music], &at),
            vec![0.0; at.len()],
        ];
        let who = |env: &Vec<f32>| {
            let sc: Vec<f32> = apps.iter().map(|l| likeness(l, &at, env, 100)).collect();
            println!("{sc:.3?}");
            pick(&sc, &["Fortnite", "Spotify", "Discord"], |_| false)
        };
        assert_eq!(who(&game).as_deref(), Some("Fortnite"));
        assert_eq!(who(&music).as_deref(), Some("Spotify"));
        // Inconnu au bataillon : mieux vaut ne rien faire que se tromper d'appli.
        assert_eq!(who(&noise(9, 1700)), None);
    }

    /// Medal enregistre Fortnite : Windows leur donne le même niveau, au bit près.
    #[test]
    fn a_recorder_does_not_hide_the_game() {
        let exes = ["Spotify", "Fortnite", "MedalEncoder"];
        let who = |ruled: &[&str]| pick(&[0.2, 0.98, 0.98], &exes, |e| ruled.contains(&e));
        assert_eq!(who(&["Spotify", "Fortnite"]).as_deref(), Some("Fortnite"));
        assert_eq!(who(&["Spotify"]), None);
        assert_eq!(who(&["Fortnite", "MedalEncoder"]), None);
        // Deux sessions de la même appli ne se gênent pas.
        let twice = pick(&[0.97, 0.98], &["chrome", "Chrome"], |_| false);
        assert_eq!(twice.as_deref(), Some("Chrome"));
    }

    /// Les règles survivent à l'enregistrement, au bit près.
    #[test]
    fn rules_are_saved_and_read_back() {
        let rules: Vec<AppRule> = presets::MUSIC
            .iter()
            .map(|p| AppRule {
                exe: "Spotify".into(),
                preset: p.name.into(),
                bands: p.bands(),
            })
            .collect();
        let text = serde_json::to_string(&rules).unwrap();
        assert_eq!(serde_json::from_str::<Vec<AppRule>>(&text).unwrap(), rules);
    }

    #[test]
    fn rules_land_on_the_right_slot_and_leave_with_the_stream() {
        let block = StreamsBlock::boxed();
        block.init();
        let mut known = Device::new(Output {
            guid: String::new(),
            eq_on: true,
            bands: mixeur_dsp::default_bands(),
            fader_db: 0.0,
            trim_db: 0.0,
        })
        .slots;
        let rules = vec![AppRule {
            exe: "Spotify".into(),
            preset: "Hi-Fi".into(),
            bands: presets::MUSIC[0].bands(),
        }];
        let (a, b) = (block.claim(7).unwrap(), block.claim(7).unwrap());
        track_slots(&block, &mut known);
        known[0].exe = Some("spotify".into());
        known[1].exe = Some("Discord".into());
        apply(&block, &known, &rules);
        assert_eq!(a.has_own.load(Ordering::Relaxed), 1);
        assert_eq!(a.own.load(), rules[0].curve());
        assert!(rules[0].curve().gain_db < -2.0, "volume compensé");
        assert_eq!(b.has_own.load(Ordering::Relaxed), 0);
        // Un autre flux reprend la case : il ne doit pas hériter du réglage de Spotify.
        a.owner.store(0, Ordering::Release);
        let again = block.claim(7).unwrap();
        assert!(std::ptr::eq(a, again));
        track_slots(&block, &mut known);
        apply(&block, &known, &rules);
        assert_eq!((again.has_own.load(Ordering::Relaxed), &known[0].exe), (0, &None));
        // Règle supprimée : retour à la courbe de la sortie.
        known[0].exe = Some("Spotify".into());
        apply(&block, &known, &rules);
        assert_eq!(a.has_own.load(Ordering::Relaxed), 1);
        apply(&block, &known, &[]);
        assert_eq!(a.has_own.load(Ordering::Relaxed), 0);
    }

    /// Le vrai trajet, sans l'APO : deux programmes jouent (-90 dB), leur son est capté et passe
    /// dans deux flux comme dans le moteur audio, et `identify` doit retrouver lequel est lequel
    /// au milieu de tout ce qui joue sur ce PC. Leur nom vient de leur exécutable : on en lance
    /// deux copies. `cargo test -p mixeur whole_path -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn whole_path_with_real_programs() {
        use mixeur_dsp::streams::StreamProcessor;
        use ringbuf::traits::{Consumer, Split};
        if let Ok(seed) = std::env::var("MIXEUR_TEST_SEED") {
            return play(seed.parse().unwrap(), 6);
        }
        let dir = std::env::temp_dir().join(format!("mixeur-flux-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut kids: Vec<_> = [("FauxJeu", "31"), ("FausseMusique", "32")]
            .iter()
            .map(|(name, seed)| {
                let exe = dir.join(format!("{name}.exe"));
                std::fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
                std::process::Command::new(exe)
                    .args(["whole_path", "--ignored"])
                    .env("MIXEUR_TEST_SEED", seed)
                    .stdout(std::process::Stdio::null())
                    .spawn()
                    .unwrap()
            })
            .collect();
        std::thread::sleep(Duration::from_millis(1200));
        loopback::com_init();
        let id = cpal::default_host().default_output_device().unwrap().id().unwrap().to_string();
        let guid = id.rsplit('.').next().unwrap().to_string();

        let block = StreamsBlock::boxed();
        block.init();
        block.per_app.store(1, Ordering::Relaxed);
        let rules = [("FauxJeu", 0), ("FausseMusique", 1)].map(|(exe, p)| AppRule {
            exe: exe.into(),
            preset: String::new(),
            bands: presets::MUSIC[p].bands(),
        });
        let stop = AtomicBool::new(false);
        let mut known = Device::new(Output {
            guid: guid.clone(),
            eq_on: true,
            bands: mixeur_dsp::default_bands(),
            fader_db: 0.0,
            trim_db: 0.0,
        })
        .slots;
        std::thread::scope(|s| {
            for (k, slot) in kids.iter().zip([block.claim(1).unwrap(), block.claim(1).unwrap()]) {
                let (pid, block, stop) = (k.id(), &block, &stop);
                s.spawn(move || {
                    let (prod, mut cons) = ringbuf::HeapRb::<[f32; 2]>::new(48_000).split();
                    let _cap = loopback::Capture::start(pid, true, prod);
                    let mut p = StreamProcessor::new(48_000.0);
                    let mut frames = [[0f32; 2]; 480];
                    while !stop.load(Ordering::Relaxed) {
                        let n = cons.pop_slice(&mut frames);
                        if n == 0 {
                            std::thread::sleep(Duration::from_millis(2));
                            continue;
                        }
                        p.process(block, slot, frames[..n].as_flattened_mut(), 2, false);
                    }
                });
            }
            std::thread::sleep(Duration::from_millis(700));
            track_slots(&block, &mut known);
            let t = Instant::now();
            let ok = identify(&block, &mut known, &rules, &guid, &stop);
            println!(
                "{ok} en {} ms : {:?} / {:?}",
                t.elapsed().as_millis(),
                known[0].exe,
                known[1].exe
            );
            apply(&block, &known, &rules);
            stop.store(true, Ordering::Relaxed);
        });
        for k in &mut kids {
            let _ = k.wait();
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(known[0].exe.as_deref(), Some("FauxJeu"));
        assert_eq!(known[1].exe.as_deref(), Some("FausseMusique"));
        assert_eq!(block.slots[0].own.load(), rules[0].curve());
        assert_eq!(block.slots[1].own.load(), rules[1].curve());
    }

    /// État des flux en direct (lecture seule), Mixeur ouvert.
    /// `cargo test -p mixeur dump_streams -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn dump_streams() {
        loopback::com_init();
        for e in crate::system::list_endpoints().iter().filter(|e| e.per_app) {
            println!("== {} {}", e.name, e.guid);
            for s in sessions(&e.guid).unwrap_or_default() {
                let level = unsafe { s.meter.GetPeakValue() }.unwrap_or(0.0);
                println!("   session {} ({}) active={} niveau={level:.4}", s.exe, s.pid, s.active);
            }
            let Ok(l) = StreamsLink::open(&e.guid) else {
                println!("   pas de zone de flux");
                continue;
            };
            let b = l.block();
            println!("   par appli : {}", b.per_app.load(Ordering::Relaxed));
            for (i, s) in b.slots.iter().enumerate() {
                if s.owner.load(Ordering::Relaxed) == 0 {
                    continue;
                }
                let (beat, pos) = (s.beat.load(Ordering::Relaxed), s.env_pos.load(Ordering::Relaxed));
                std::thread::sleep(Duration::from_millis(100));
                let peak = (1..1500).map(|d| s.env_at(pos.wrapping_sub(d))).fold(0.0, f32::max);
                println!(
                    "   case {i} flux {} tourne={} niveau={peak:.4} reglage_propre={} graves={:+.1} presence={:+.1}",
                    s.id.load(Ordering::Relaxed),
                    s.beat.load(Ordering::Relaxed) != beat,
                    s.has_own.load(Ordering::Relaxed),
                    s.own.load().bands[1].gain_db,
                    s.own.load().bands[4].gain_db,
                );
            }
        }
    }

    /// Ouvre un son dans différents formats sur chaque sortie, comme le font les applis.
    /// `cargo test -p mixeur open_formats -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn open_formats() {
        use windows::Win32::Media::Multimedia::WAVE_FORMAT_IEEE_FLOAT;
        loopback::com_init();
        unsafe {
            let en: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).unwrap();
            for e in crate::system::list_endpoints() {
                if e.flow != crate::system::Flow::Render {
                    continue;
                }
                println!("== {} mixeur={} par_appli={}", e.name, e.installed, e.per_app);
                let id = windows::core::HSTRING::from(format!("{{0.0.0.00000000}}.{}", e.guid));
                let dev = en.GetDevice(&id).unwrap();
                for (tag, bits) in [(WAVE_FORMAT_IEEE_FLOAT as u16, 32u16), (1, 16), (1, 24)] {
                    for (ch, rate) in [(2u16, 48_000u32), (2, 44_100), (2, 96_000), (1, 48_000), (6, 48_000), (8, 48_000)] {
                        let align = ch * bits / 8;
                        let f = WAVEFORMATEX {
                            wFormatTag: tag,
                            nChannels: ch,
                            nSamplesPerSec: rate,
                            nAvgBytesPerSec: rate * align as u32,
                            nBlockAlign: align,
                            wBitsPerSample: bits,
                            cbSize: 0,
                        };
                        let mut res = Vec::new();
                        let c: IAudioClient = dev.Activate(CLSCTX_ALL, None).unwrap();
                        let mut near = std::ptr::null_mut();
                        let hr = c.IsFormatSupported(AUDCLNT_SHAREMODE_SHARED, &f, Some(&mut near));
                        res.push(format!("supporte {:08X}{}", hr.0, if near.is_null() { "" } else { "+proche" }));
                        for flags in [0, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY] {
                            let c: IAudioClient = dev.Activate(CLSCTX_ALL, None).unwrap();
                            let r = c.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 1_000_000, 0, &f, None);
                            let n = if flags == 0 { "simple" } else { "converti" };
                            res.push(match r {
                                Ok(()) => format!("{n} ok"),
                                Err(e) => format!("{n} {:08X}", e.code().0),
                            });
                        }
                        println!("   {bits} bits {ch} ch {rate} : {}", res.join("  "));
                    }
                }
            }
        }
    }

    /// Écoute 45 s sans rien jouer et note tout ce qui fait du bruit : quelle appli, ce qui entre
    /// dans Mixeur et ce qui en sort. `cargo test -p mixeur watch_silence -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn watch_silence() {
        loopback::com_init();
        let outs: Vec<_> = crate::system::list_endpoints()
            .into_iter()
            .filter(|e| e.flow == crate::system::Flow::Render)
            .map(|e| {
                let s = sessions(&e.guid).unwrap_or_default();
                let l = ApoLink::open(&e.guid).ok();
                (e, s, l)
            })
            .collect();
        for (e, s, l) in &outs {
            let names: Vec<_> = s.iter().filter(|s| s.active).map(|s| s.exe.as_str()).collect();
            println!("{} : actives {names:?}, moteur {}", e.name, l.is_some());
            if let Some(l) = l {
                let v = l.block().settings();
                println!("   volume {:+.1} dB, eq {}, voix {}", v.gain_db, v.eq_on, v.voice.any_on());
            }
        }
        let t0 = Instant::now();
        let mut top: HashMap<String, (f32, u32, u128, u128)> = HashMap::new();
        while t0.elapsed() < Duration::from_secs(45) {
            for (e, s, l) in &outs {
                let mut note = |what: String, v: f32| {
                    if v > 1e-7 {
                        let ms = t0.elapsed().as_millis();
                        let x = top.entry(format!("{} / {what}", e.name)).or_insert((0.0, 0, ms, ms));
                        *x = (x.0.max(v), x.1 + 1, x.2, ms);
                    }
                };
                for s in s {
                    note(format!("appli {}", s.exe), unsafe { s.meter.GetPeakValue() }.unwrap_or(0.0));
                }
                if let Some(l) = l {
                    let b = l.block();
                    let f = |p: &std::sync::atomic::AtomicU32| f32::from_bits(p.load(Ordering::Relaxed));
                    note("entre dans Mixeur".into(), f(&b.peak_in[0]).max(f(&b.peak_in[1])));
                    note("sort de Mixeur".into(), f(&b.peak_out[0]).max(f(&b.peak_out[1])));
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        for (k, (v, n, a, b)) in &top {
            println!("{k} : max {:.1} dB, {n} releves, de {a} a {b} ms", 20.0 * v.log10());
        }
        println!("fini, {} sources", top.len());
    }

    /// Les flux qui jouent là, maintenant, sans rien modifier : qui serait reconnu ?
    /// `cargo test -p mixeur live_identify -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn live_identify() {
        loopback::com_init();
        let rules: Vec<AppRule> = ["Spotify", "FortniteClient-Win64-Shipping"]
            .map(|exe| AppRule {
                exe: exe.into(),
                preset: String::new(),
                bands: presets::MUSIC[0].bands(),
            })
            .into();
        for e in crate::system::list_endpoints().iter().filter(|e| e.per_app) {
            let Ok(l) = StreamsLink::open(&e.guid) else { continue };
            let mut known: Vec<Known> = l
                .block()
                .slots
                .iter()
                .map(|s| Known {
                    id: match s.owner.load(Ordering::Relaxed) {
                        0 => 0,
                        _ => s.id.load(Ordering::Relaxed),
                    },
                    beat: 0,
                    exe: None,
                    tries: 0,
                    next_try: Instant::now(),
                })
                .collect();
            let stop = AtomicBool::new(false);
            identify(l.block(), &mut known, &rules, &e.guid, &stop);
            for k in known.iter().filter(|k| k.id != 0) {
                println!("{} flux {} -> {:?}", e.name, k.id, k.exe);
            }
        }
    }

    /// Du silence joué pour de vrai sur une sortie traitée par Mixeur : rien ne doit en sortir.
    /// (Sur les haut-parleurs, pour ne pas gêner le casque.)
    /// `cargo test -p mixeur silence_stays_silent -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn silence_stays_silent() {
        loopback::com_init();
        let e = crate::system::list_endpoints()
            .into_iter()
            .find(|e| e.per_app && e.name.contains("Haut-parleurs"))
            .expect("haut-parleurs");
        let dev = cpal::default_host()
            .output_devices()
            .unwrap()
            .find(|d| d.id().is_ok_and(|i| i.to_string().ends_with(&e.guid)))
            .expect("sortie");
        let cfg = dev.default_output_config().unwrap().config();
        let s = dev
            .build_output_stream(cfg, |o: &mut [f32], _: &_| o.fill(0.0), |_| {}, None)
            .unwrap();
        s.play().unwrap();
        std::thread::sleep(Duration::from_millis(500));
        let efx = ApoLink::open(&e.guid).expect("moteur");
        let b = efx.block();
        let (beat, mut out, mut n) = (b.heartbeat.load(Ordering::Relaxed), 0f32, 0u32);
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(20) {
            for p in &b.peak_out {
                out = out.max(f32::from_bits(p.load(Ordering::Relaxed)));
            }
            n += 1;
            std::thread::sleep(Duration::from_millis(3));
        }
        let blocks = b.heartbeat.load(Ordering::Relaxed).wrapping_sub(beat);
        println!("{blocks} blocs traités, {n} relevés, sortie max {out:e}");
        assert!(blocks > 1000, "le moteur n'a pas tourné");
        assert!(out < 1e-7);
    }
}
