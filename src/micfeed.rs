//! Ce que Mixeur ajoute à ton micro : la soundboard et le son des applis que tu partages.
//!
//!   soundboard ─┐
//!   Spotify ────┼─► thread "micfeed" ─► anneau partagé ─► APO du micro ─► Discord, OBS…
//!   jeu ────────┘        (garde ~40 ms d'avance)
//!
//!   soundboard ─► sortie par défaut (ton casque) : pour que tu entendes aussi tes sons.
//!
//! C'est l'APO qui donne le rythme : le thread ne fait que remplir l'anneau quand il se vide.
//! Le son des applis, lui, arrive à l'horloge du casque : un `Link` (rééchantillonneur avec
//! correction de dérive, le même que la console) fait le pont entre les deux horloges.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use ringbuf::HeapRb;
use ringbuf::traits::Split;

use crate::dsp::link::Link;
use crate::dsp::params::AtomicF32;
use crate::loopback::{self, AudioApp, Capture};
use crate::soundboard::{self, Clip, Cmd, Player, RATE, Remote};
use crate::system::ApoLink;

/// Avance maintenue dans l'anneau de l'APO (40 ms).
const LEAD: usize = 1920;
/// Réserve du rééchantillonneur des applis partagées (40 ms).
const SHARE_LEAD: usize = 1920;

pub struct FeedShared {
    pub sb_mic: AtomicF32,
    pub sb_monitor: AtomicF32,
    pub share: AtomicF32,
    /// GUID du micro (APO) qui reçoit le son.
    pub target: Mutex<Option<String>>,
    links: Mutex<Vec<(u64, Link)>>,
    /// Une appli écoute le micro en ce moment (l'APO tourne).
    pub listening: AtomicBool,
    /// Crête de ce qui est envoyé dans le micro (pour le vumètre).
    pub level: AtomicF32,
    stop: AtomicBool,
}

struct Source {
    pid: u32,
    include: bool,
    link_id: u64,
    capture: Capture,
}

/// Envoie les ordres de lecture aux deux lecteurs (micro, casque). Clonable : l'interface
/// et le thread des raccourcis globaux s'en servent tous les deux.
#[derive(Clone)]
pub struct PlayHandle(Arc<Mutex<[Remote; 2]>>);

impl PlayHandle {
    fn send(&self, cmd: impl Fn() -> Cmd) {
        if let Ok(mut r) = self.0.lock() {
            for remote in r.iter_mut() {
                remote.send(cmd());
            }
        }
    }

    /// Joue depuis le début (relance le son s'il jouait déjà).
    pub fn play(&self, id: u64, clip: &Clip, gain: f32) {
        self.send(|| Cmd::Stop(id));
        self.send(|| Cmd::Play {
            id,
            clip: clip.clone(),
            gain,
        });
    }

    pub fn stop(&self, id: u64) {
        self.send(|| Cmd::Stop(id));
    }

    pub fn stop_all(&self) {
        self.send(|| Cmd::StopAll);
    }
}

/// Quelles applis partager, et ce qu'on en voit. Géré par le thread "share" : il tourne même
/// quand la fenêtre de Mixeur est cachée (l'interface ne se redessine plus à ce moment-là).
#[derive(Default)]
pub struct ShareState {
    /// 0 = coupé, 1 = applis choisies, 2 = tout le PC (sauf Mixeur).
    pub mode: u32,
    pub apps: Vec<String>,
    /// Applis qui ont du son ouvert (rafraîchi toutes les 2 s).
    pub seen: Vec<AudioApp>,
    /// Captures en échec : (pid, message).
    pub errors: Vec<(u32, String)>,
    changed: bool,
}

pub struct MicFeed {
    pub shared: Arc<FeedShared>,
    pub player: PlayHandle,
    share: Arc<Mutex<ShareState>>,
    _monitor: Option<cpal::Stream>,
    threads: Vec<JoinHandle<()>>,
}

impl MicFeed {
    pub fn new(sb_mic: f32, sb_monitor: f32, share: f32) -> MicFeed {
        let shared = Arc::new(FeedShared {
            sb_mic: AtomicF32::new(sb_mic),
            sb_monitor: AtomicF32::new(sb_monitor),
            share: AtomicF32::new(share),
            target: Mutex::new(None),
            links: Mutex::new(Vec::new()),
            listening: AtomicBool::new(false),
            level: AtomicF32::new(0.0),
            stop: AtomicBool::new(false),
        });
        let share_state = Arc::new(Mutex::new(ShareState::default()));
        let (to_mic, mic_player) = soundboard::player();
        let (to_monitor, monitor_player) = soundboard::player();
        let mut threads = Vec::new();
        let s = shared.clone();
        threads.extend(
            std::thread::Builder::new()
                .name("micfeed".into())
                .spawn(move || feed_loop(s, mic_player))
                .ok(),
        );
        let (s, st) = (shared.clone(), share_state.clone());
        threads.extend(
            std::thread::Builder::new()
                .name("share".into())
                .spawn(move || share_loop(s, st))
                .ok(),
        );
        MicFeed {
            _monitor: open_monitor(monitor_player, shared.clone()),
            shared,
            player: PlayHandle(Arc::new(Mutex::new([to_mic, to_monitor]))),
            share: share_state,
            threads,
        }
    }

    pub fn set_target(&self, guid: Option<String>) {
        if let Ok(mut t) = self.shared.target.lock()
            && *t != guid
        {
            *t = guid;
        }
    }

    /// Choisit ce qu'on partage (appliqué par le thread "share", tout de suite).
    pub fn set_share(&self, mode: u32, apps: &[String]) {
        if let Ok(mut s) = self.share.lock()
            && (s.mode != mode || s.apps != apps)
        {
            s.mode = mode;
            s.apps = apps.to_vec();
            s.changed = true;
        }
    }

    pub fn seen_apps(&self) -> Vec<AudioApp> {
        self.share
            .lock()
            .map(|s| s.seen.clone())
            .unwrap_or_default()
    }

    /// Erreurs de capture : (pid, message).
    pub fn source_errors(&self) -> Vec<(u32, String)> {
        self.share
            .lock()
            .map(|s| s.errors.clone())
            .unwrap_or_default()
    }
}

impl Drop for MicFeed {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

/// Garde les captures d'applis en accord avec le choix de l'utilisateur et les applis lancées.
fn share_loop(shared: Arc<FeedShared>, state: Arc<Mutex<ShareState>>) {
    let mut sources: Vec<Source> = Vec::new();
    let mut next_id = 1u64;
    let mut next_scan = Instant::now();
    while !shared.stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(100));
        let (changed, mode) = state
            .lock()
            .map(|s| (s.changed, s.mode))
            .unwrap_or((false, 0));
        if !changed && Instant::now() < next_scan {
            continue;
        }
        next_scan = Instant::now() + Duration::from_secs(2);
        // Partage coupé : inutile d'interroger Windows sur les applis toutes les 2 s.
        let seen = if mode == 0 {
            Vec::new()
        } else {
            loopback::list_audio_apps()
        };
        let (mode, apps) = match state.lock() {
            Ok(mut s) => {
                s.changed = false;
                s.seen = seen.clone();
                (s.mode, s.apps.clone())
            }
            Err(_) => continue,
        };
        let wanted: Vec<(u32, bool)> = match mode {
            1 => seen
                .iter()
                .filter(|a| apps.iter().any(|n| n.eq_ignore_ascii_case(&a.exe)))
                .map(|a| (a.pid, true))
                .collect(),
            // Tout le PC sauf Mixeur (sinon ton retour micro et la soundboard se doubleraient).
            2 => vec![(std::process::id(), false)],
            _ => Vec::new(),
        };

        let gone: Vec<u64> = sources
            .iter()
            .filter(|s| !wanted.contains(&(s.pid, s.include)))
            .map(|s| s.link_id)
            .collect();
        if !gone.is_empty() {
            sources.retain(|s| !gone.contains(&s.link_id)); // Drop : arrête la capture
            if let Ok(mut links) = shared.links.lock() {
                links.retain(|(id, _)| !gone.contains(id));
            }
        }
        for &(pid, include) in &wanted {
            if sources.iter().any(|s| s.pid == pid && s.include == include) {
                continue;
            }
            let (prod, cons) = HeapRb::<[f32; 2]>::new(RATE as usize).split();
            let id = next_id;
            next_id += 1;
            if let Ok(mut links) = shared.links.lock() {
                links.push((id, Link::new(cons, RATE, RATE, SHARE_LEAD)));
            }
            sources.push(Source {
                pid,
                include,
                link_id: id,
                capture: Capture::start(pid, include, prod),
            });
        }
        let errors: Vec<(u32, String)> = sources
            .iter()
            .filter_map(|s| s.capture.failed().map(|e| (s.pid, e)))
            .collect();
        if let Ok(mut s) = state.lock() {
            s.errors = errors;
        }
    }
}

/// Sortie "pour toi" de la soundboard : la sortie par défaut de Windows.
fn open_monitor(mut player: Player, shared: Arc<FeedShared>) -> Option<cpal::Stream> {
    let device = cpal::default_host().default_output_device()?;
    let config = cpal::StreamConfig {
        channels: 2,
        sample_rate: RATE,
        buffer_size: cpal::BufferSize::Default,
    };
    let mut mix = vec![[0.0f32; 2]; RATE as usize];
    let stream = device
        .build_output_stream::<f32, _, _>(
            config,
            move |data: &mut [f32], _| {
                let gain = shared.sb_monitor.load();
                for out in data.chunks_mut(mix.len() * 2) {
                    let block = &mut mix[..out.len() / 2];
                    block.fill([0.0; 2]);
                    player.render_add(block, gain);
                    for (o, f) in out.chunks_exact_mut(2).zip(block.iter()) {
                        o[0] = f[0];
                        o[1] = f[1];
                    }
                }
            },
            |_| {},
            None,
        )
        .ok()?;
    stream.play().ok()?;
    Some(stream)
}

fn feed_loop(shared: Arc<FeedShared>, mut player: Player) {
    raise_priority();
    let mut link: Option<ApoLink> = None;
    let mut linked_guid: Option<String> = None;
    let mut retry = Instant::now();
    let mut last_beat = 0u32;
    let mut beat_at = Instant::now() - Duration::from_secs(10);
    let mut buf = vec![[0.0f32; 2]; LEAD];
    let mut tmp = vec![[0.0f32; 2]; LEAD];

    // Rythme adaptatif : toutes les 2 ms quand du son part dans le micro, sinon on dort plus
    // longtemps (moins de réveils = moins de CPU et de batterie). L'avance de 40 ms de l'anneau
    // couvre largement ces délais.
    let mut nap = Duration::from_millis(20);
    while !shared.stop.load(Ordering::Relaxed) {
        std::thread::sleep(nap);
        nap = Duration::from_millis(20);

        // (Re)connexion à la mémoire partagée du micro choisi.
        let target = shared.target.lock().ok().and_then(|t| t.clone());
        if target != linked_guid {
            link = None;
            linked_guid = target.clone();
            retry = Instant::now();
        }
        if link.is_none() && Instant::now() >= retry {
            link = target.as_deref().and_then(|g| ApoLink::open(g).ok());
            retry = Instant::now() + Duration::from_secs(1);
        }
        let Some(l) = &link else {
            idle(&shared, &mut player);
            continue;
        };
        let block = l.block();

        // L'APO tourne-t-il (une appli écoute le micro) ?
        let beat = block.heartbeat.load(Ordering::Relaxed);
        if beat != last_beat {
            last_beat = beat;
            beat_at = Instant::now();
        }
        let listening = beat_at.elapsed() < Duration::from_millis(150);
        if !listening {
            idle(&shared, &mut player);
            continue;
        }
        shared.listening.store(true, Ordering::Relaxed);
        let busy =
            player.is_playing() || shared.links.lock().map(|l| !l.is_empty()).unwrap_or(false);
        nap = Duration::from_millis(if busy { 2 } else { 10 });

        let need = LEAD.saturating_sub(block.inject.fill());
        if need < 96 {
            continue;
        }
        let out = &mut buf[..need];
        out.fill([0.0; 2]);
        player.render_add(out, shared.sb_mic.load());
        let share = shared.share.load();
        if let Ok(mut links) = shared.links.lock() {
            for (_, lk) in links.iter_mut() {
                let t = &mut tmp[..need];
                t.fill([0.0; 2]);
                lk.render_add(t);
                for (o, s) in out.iter_mut().zip(t.iter()) {
                    o[0] += s[0] * share;
                    o[1] += s[1] * share;
                }
            }
        }
        let peak = out
            .iter()
            .fold(0f32, |m, f| m.max(f[0].abs()).max(f[1].abs()));
        shared.level.store_max(peak);
        block.inject.push(out);
    }
}

/// Personne n'écoute le micro : on ne prépare rien (sinon le son partirait en retard).
fn idle(shared: &FeedShared, player: &mut Player) {
    shared.listening.store(false, Ordering::Relaxed);
    player.drop_all();
    if let Ok(mut links) = shared.links.lock() {
        for (_, l) in links.iter_mut() {
            l.flush();
        }
    }
}

fn raise_priority() {
    use windows::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL,
    };
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
    }
}

#[cfg(test)]
impl PlayHandle {
    /// Une poignée reliée à deux lecteurs, sans ouvrir de son (pour les tests).
    pub fn detached() -> (PlayHandle, Player, Player) {
        let (a, pa) = soundboard::player();
        let (b, pb) = soundboard::player();
        (PlayHandle(Arc::new(Mutex::new([a, b]))), pa, pb)
    }
}
