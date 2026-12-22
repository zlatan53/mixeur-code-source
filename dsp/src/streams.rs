//! L'égaliseur par application : un petit traitement par flux, avant le mélange de Windows.
//!
//! Windows crée un effet "de flux" (SFX) pour chaque son ouvert par une appli, mais ne lui dit
//! pas de quelle appli il s'agit. Chaque flux prend donc une case dans une zone partagée et y
//! publie son niveau, milliseconde par milliseconde. Mixeur compare ces niveaux à ceux des
//! applis (qu'il connaît, lui) pour savoir qui est qui, puis dépose la courbe voulue dans la case.
//!
//! Zone à part de `SharedBlock` : Mixeur et l'APO restent compatibles si l'un des deux ne la
//! connaît pas encore.

use std::sync::atomic::{AtomicU32, Ordering};

use crate::biquad::{BandSettings, Biquad, Coeffs, FilterKind};
use crate::processor::MAX_CHANNELS;
use crate::shared::SharedBand;
use crate::{NB_BANDS, default_bands};

pub const MAGIC: u32 = 0x4D58_5354; // "MXST"
pub const LAYOUT: u32 = 1;
/// Flux simultanés par sortie. Au-delà, le son passe avec la courbe de la sortie.
pub const NB_SLOTS: usize = 32;
/// Historique de niveau : 2 secondes, une valeur par milliseconde.
pub const ENV_LEN: usize = 2048;

pub fn mapping_name(endpoint_guid: &str) -> String {
    format!("Global\\Mixeur.Streams.{}", endpoint_guid.to_ascii_lowercase())
}

/// Une courbe et le volume qui va avec (la baisse anti-saturation).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Curve {
    pub gain_db: f32,
    pub bands: [BandSettings; NB_BANDS],
}

impl Curve {
    pub fn neutral() -> Curve {
        Curve {
            gain_db: 0.0,
            bands: default_bands(),
        }
    }
}

#[repr(C)]
#[derive(Default)]
pub struct SharedCurve {
    /// Change après chaque écriture : le flux ne recalcule ses filtres que là.
    version: AtomicU32,
    gain_db: AtomicU32,
    bands: [SharedBand; NB_BANDS],
}

impl SharedCurve {
    pub fn load(&self) -> Curve {
        let f = |a: &AtomicU32| f32::from_bits(a.load(Ordering::Relaxed));
        Curve {
            gain_db: f(&self.gain_db),
            bands: std::array::from_fn(|i| {
                let b = &self.bands[i];
                BandSettings {
                    enabled: b.enabled.load(Ordering::Relaxed) != 0,
                    kind: FilterKind::from_u32(b.kind.load(Ordering::Relaxed)),
                    freq: f(&b.freq),
                    gain_db: f(&b.gain_db),
                    q: f(&b.q),
                }
            }),
        }
    }

    /// Écrit la courbe si elle a changé.
    pub fn store(&self, c: &Curve) {
        if self.version.load(Ordering::Relaxed) != 0 && self.load() == *c {
            return;
        }
        let set = |a: &AtomicU32, v: f32| a.store(v.to_bits(), Ordering::Relaxed);
        set(&self.gain_db, c.gain_db);
        for (b, s) in self.bands.iter().zip(&c.bands) {
            b.enabled.store(s.enabled as u32, Ordering::Relaxed);
            b.kind.store(s.kind.to_u32(), Ordering::Relaxed);
            set(&b.freq, s.freq);
            set(&b.gain_db, s.gain_db);
            set(&b.q, s.q);
        }
        self.version.fetch_add(1, Ordering::Release);
    }
}

/// La case d'un flux.
#[repr(C)]
pub struct Slot {
    /// Processus audiodg qui l'occupe (0 = libre).
    pub owner: AtomicU32,
    /// Numéro unique du flux : change quand la case est reprise par un autre.
    pub id: AtomicU32,
    /// Avance à chaque bloc traité.
    pub beat: AtomicU32,
    /// Mixeur : ce flux a sa propre courbe (sinon celle de la sortie).
    pub has_own: AtomicU32,
    pub own: SharedCurve,
    /// Millisecondes écrites depuis le début dans `env`.
    pub env_pos: AtomicU32,
    env: [AtomicU32; ENV_LEN],
}

impl Slot {
    pub fn boxed() -> Box<Slot> {
        unsafe { Box::<Slot>::new_zeroed().assume_init() }
    }

    fn push_env(&self, peak: f32) {
        let p = self.env_pos.load(Ordering::Relaxed);
        self.env[p as usize % ENV_LEN].store(peak.to_bits(), Ordering::Relaxed);
        self.env_pos.store(p.wrapping_add(1), Ordering::Release);
    }

    /// Niveau crête de la milliseconde `pos` (0 si elle n'est plus, ou pas encore, là).
    pub fn env_at(&self, pos: u32) -> f32 {
        let age = self.env_pos.load(Ordering::Acquire).wrapping_sub(pos);
        if age == 0 || age as usize > ENV_LEN {
            return 0.0;
        }
        f32::from_bits(self.env[pos as usize % ENV_LEN].load(Ordering::Relaxed))
    }
}

#[repr(C)]
pub struct StreamsBlock {
    pub magic: AtomicU32,
    pub layout: AtomicU32,
    next_id: AtomicU32,
    /// Mixeur : c'est ici que l'égaliseur se fait (celui de la sortie est alors coupé).
    /// À 0, tous les flux passent sans être touchés.
    pub per_app: AtomicU32,
    /// La courbe de la sortie, pour les applis sans réglage.
    pub default: SharedCurve,
    pub slots: [Slot; NB_SLOTS],
}

impl StreamsBlock {
    pub fn boxed() -> Box<StreamsBlock> {
        unsafe { Box::<StreamsBlock>::new_zeroed().assume_init() }
    }

    pub fn is_valid(&self) -> bool {
        self.magic.load(Ordering::Acquire) == MAGIC && self.layout.load(Ordering::Relaxed) == LAYOUT
    }

    pub fn init(&self) {
        self.layout.store(LAYOUT, Ordering::Relaxed);
        self.default.store(&Curve::neutral());
        self.magic.store(MAGIC, Ordering::Release);
    }

    /// [APO] Prend une case libre, ou abandonnée par un audiodg disparu.
    pub fn claim(&self, pid: u32) -> Option<&Slot> {
        for s in &self.slots {
            let cur = s.owner.load(Ordering::Acquire);
            if cur == pid
                || s.owner
                    .compare_exchange(cur, pid, Ordering::AcqRel, Ordering::Relaxed)
                    .is_err()
            {
                continue;
            }
            s.has_own.store(0, Ordering::Relaxed);
            s.env_pos.store(0, Ordering::Relaxed);
            let id = self.next_id.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
            s.id.store(id.max(1), Ordering::Release);
            return Some(s);
        }
        None
    }
}

/// Une chaîne de filtres prête à tourner.
struct Chain {
    filters: [[Biquad; NB_BANDS]; MAX_CHANNELS],
    active: [bool; NB_BANDS],
    gain: f32,
}

impl Chain {
    fn new(c: &Curve, sample_rate: f32) -> Chain {
        let mut filters = [[Biquad::default(); NB_BANDS]; MAX_CHANNELS];
        let mut active = [false; NB_BANDS];
        for (i, b) in c.bands.iter().enumerate() {
            active[i] = b.enabled && (b.gain_db != 0.0 || !b.kind.has_gain());
            let co = Coeffs::design(b, sample_rate);
            for ch in &mut filters {
                ch[i].set_coeffs(co);
            }
        }
        Chain {
            filters,
            active,
            gain: 10f32.powf(c.gain_db / 20.0),
        }
    }

    #[inline]
    fn process(&mut self, ch: usize, x: f32) -> f32 {
        let mut y = x;
        for (f, on) in self.filters[ch].iter_mut().zip(self.active) {
            if on {
                y = f.process(y);
            }
        }
        y * self.gain
    }
}

/// Ce qui décide de la courbe d'un flux ; si ça n'a pas bougé, il n'y a rien à recalculer.
type Source = (bool, bool, u32);

pub struct StreamProcessor {
    sample_rate: f32,
    cur: Chain,
    /// L'ancienne courbe, le temps du fondu (30 ms) : changer de réglage ne claque pas.
    old: Option<Chain>,
    fade: f32,
    seen: Option<Source>,
    env_peak: f32,
    env_count: f32,
    /// Trames de silence d'affilée : une fois les filtres vidés, on ne calcule plus rien.
    quiet: u32,
}

impl StreamProcessor {
    pub fn new(sample_rate: f32) -> Self {
        StreamProcessor {
            sample_rate,
            cur: Chain::new(&Curve::neutral(), sample_rate),
            old: None,
            fade: 1.0,
            seen: None,
            env_peak: 0.0,
            env_count: 0.0,
            quiet: 0,
        }
    }

    fn refresh(&mut self, block: &StreamsBlock, slot: &Slot) {
        if self.old.is_some() {
            return; // un fondu à la fois
        }
        let on = block.per_app.load(Ordering::Relaxed) != 0;
        let own = on && slot.has_own.load(Ordering::Acquire) != 0;
        let from = if own { &slot.own } else { &block.default };
        let version = if on { from.version.load(Ordering::Acquire) } else { 0 };
        let src = (on, own, version);
        if self.seen == Some(src) {
            return;
        }
        let curve = if on { from.load() } else { Curve::neutral() };
        let next = Chain::new(&curve, self.sample_rate);
        // Tout premier bloc : rien à quoi raccorder, on démarre directement.
        if self.seen.is_some() {
            self.old = Some(std::mem::replace(&mut self.cur, next));
            self.fade = 0.0;
        } else {
            self.cur = next;
        }
        self.seen = Some(src);
    }

    /// Traite un bloc sur place. `silent` : Windows annonce du silence (`buf` est à zéro).
    /// Retourne `false` si la sortie est encore du silence.
    pub fn process(
        &mut self,
        block: &StreamsBlock,
        slot: &Slot,
        buf: &mut [f32],
        channels: usize,
        silent: bool,
    ) -> bool {
        self.refresh(block, slot);
        let per_ms = self.sample_rate / 1000.0;
        for frame in buf.chunks_exact(channels) {
            for s in frame {
                self.env_peak = self.env_peak.max(s.abs());
            }
            self.env_count += 1.0;
            if self.env_count >= per_ms {
                self.env_count -= per_ms;
                slot.push_env(self.env_peak);
                self.env_peak = 0.0;
            }
        }
        slot.beat.fetch_add(1, Ordering::Relaxed);

        self.quiet = if silent {
            self.quiet.saturating_add((buf.len() / channels) as u32)
        } else {
            0
        };
        if self.quiet as f32 > self.sample_rate * 0.25 {
            self.old = None;
            self.fade = 1.0;
            return false;
        }

        let step = 1.0 / (0.030 * self.sample_rate);
        for frame in buf.chunks_exact_mut(channels) {
            if let Some(old) = &mut self.old {
                self.fade = (self.fade + step).min(1.0);
                for (ch, s) in frame.iter_mut().enumerate().take(MAX_CHANNELS) {
                    let (a, b) = (old.process(ch, *s), self.cur.process(ch, *s));
                    *s = a + (b - a) * self.fade;
                }
                if self.fade >= 1.0 {
                    self.old = None;
                }
            } else {
                for (ch, s) in frame.iter_mut().enumerate().take(MAX_CHANNELS) {
                    *s = self.cur.process(ch, *s);
                }
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn boosted(band: usize, db: f32) -> Curve {
        let mut c = Curve::neutral();
        c.bands[band].gain_db = db;
        c
    }

    fn tone(freq: f32, start: usize, n: usize) -> Vec<f32> {
        (start..start + n)
            .flat_map(|i| {
                let t = std::f64::consts::TAU * freq as f64 * i as f64 / 48_000.0;
                [(t.sin() * 0.1) as f32; 2]
            })
            .collect()
    }

    fn run(p: &mut StreamProcessor, b: &StreamsBlock, s: &Slot, freq: f32, blocks: usize) -> f32 {
        let mut last = 0f32;
        for k in 0..blocks {
            let mut buf = tone(freq, k * 480, 480);
            assert!(p.process(b, s, &mut buf, 2, false));
            last = buf.iter().fold(0.0, |m, x| m.max(x.abs()));
        }
        last
    }

    /// Le cœur de la demande : deux applis en même temps, chacune sa courbe, sans mélange.
    #[test]
    fn two_streams_get_their_own_curves() {
        let b = StreamsBlock::boxed();
        b.init();
        b.per_app.store(1, Ordering::Relaxed);
        let (game, music) = (b.claim(7).unwrap(), b.claim(7).unwrap());
        assert_ne!(game.id.load(Ordering::Relaxed), music.id.load(Ordering::Relaxed));
        game.own.store(&boosted(3, 12.0)); // +12 dB à 800 Hz
        game.has_own.store(1, Ordering::Release);
        music.own.store(&boosted(3, -12.0));
        music.has_own.store(1, Ordering::Release);
        let (mut pg, mut pm) = (StreamProcessor::new(48_000.0), StreamProcessor::new(48_000.0));
        let (g, m) = (run(&mut pg, &b, game, 800.0, 50), run(&mut pm, &b, music, 800.0, 50));
        assert!((g - 0.398).abs() < 0.01, "jeu {g}");
        assert!((m - 0.0251).abs() < 0.002, "musique {m}");
    }

    #[test]
    fn unknown_streams_follow_the_device_and_off_is_bit_exact() {
        let b = StreamsBlock::boxed();
        b.init();
        b.default.store(&boosted(3, 6.0));
        let s = b.claim(7).unwrap();
        let mut p = StreamProcessor::new(48_000.0);
        let mut buf = tone(800.0, 0, 480);
        let orig = buf.clone();
        p.process(&b, s, &mut buf, 2, false);
        assert_eq!(buf, orig, "éteint : le son passe au bit près");
        b.per_app.store(1, Ordering::Relaxed);
        let v = run(&mut p, &b, s, 800.0, 50);
        assert!((v - 0.1995).abs() < 0.005, "{v}");
    }

    /// Changer de courbe en plein son ne fait pas de saut entre deux échantillons.
    #[test]
    fn switching_curves_does_not_click() {
        let b = StreamsBlock::boxed();
        b.init();
        b.per_app.store(1, Ordering::Relaxed);
        let s = b.claim(7).unwrap();
        let mut p = StreamProcessor::new(48_000.0);
        let (mut prev, mut jump) = (0f32, 0f32);
        for k in 0..100 {
            if k == 50 {
                s.own.store(&boosted(1, 6.0));
                s.has_own.store(1, Ordering::Release);
            }
            let mut buf = tone(100.0, k * 480, 480);
            p.process(&b, s, &mut buf, 2, false);
            for f in buf.chunks_exact(2) {
                jump = jump.max((f[0] - prev).abs());
                prev = f[0];
            }
        }
        // Pente maximale normale d'un sinus à 100 Hz de cette amplitude (~0,2) : 0,0026.
        assert!(jump < 0.0032, "saut {jump}");
    }

    #[test]
    fn slots_are_reused_and_stale_ones_reclaimed() {
        let b = StreamsBlock::boxed();
        b.init();
        for _ in 0..NB_SLOTS {
            assert!(b.claim(7).is_some());
        }
        assert!(b.claim(7).is_none(), "plein");
        b.slots[5].owner.store(0, Ordering::Release);
        assert!(std::ptr::eq(b.claim(7).unwrap(), &b.slots[5]));
        assert!(b.claim(8).is_some(), "un nouvel audiodg reprend les cases de l'ancien");
    }

    #[test]
    fn silence_costs_nothing_and_level_is_published() {
        let b = StreamsBlock::boxed();
        b.init();
        let s = b.claim(7).unwrap();
        let mut p = StreamProcessor::new(48_000.0);
        run(&mut p, &b, s, 1000.0, 10);
        let pos = s.env_pos.load(Ordering::Relaxed);
        assert_eq!(pos, 100);
        assert!((s.env_at(pos - 1) - 0.1).abs() < 0.001);
        assert_eq!(s.env_at(pos), 0.0);
        let mut zero = vec![0.0; 960];
        let still = (0..40).filter(|_| p.process(&b, s, &mut zero, 2, true)).count();
        assert!(still <= 26, "{still}");
        assert_eq!(s.env_at(s.env_pos.load(Ordering::Relaxed) - 1), 0.0);
    }
}
