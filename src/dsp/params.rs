//! Paramètres partagés entre l'interface et le thread audio, sans aucun verrou.
//!
//! Le thread audio ne doit jamais attendre (pas de Mutex, pas d'allocation),
//! sinon on entend des craquements. On passe donc tout par des atomiques.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use super::biquad::{BandSettings, FilterKind};

/// Une seule définition, partagée avec l'APO.
pub use mixeur_dsp::{NB_BANDS, default_bands};
/// Bus de sortie : A1, A2 (périphériques réels), B1 (câble virtuel).
pub const NB_BUSES: usize = 3;
pub const BUS_LABELS: [&str; NB_BUSES] = ["A1", "A2", "B1"];

/// Un f32 rangé dans un AtomicU32 (même taille, on stocke ses bits).
#[derive(Default)]
pub struct AtomicF32(AtomicU32);

impl AtomicF32 {
    pub fn new(v: f32) -> Self {
        AtomicF32(AtomicU32::new(v.to_bits()))
    }
    pub fn load(&self) -> f32 {
        f32::from_bits(self.0.load(Ordering::Relaxed))
    }
    pub fn store(&self, v: f32) {
        self.0.store(v.to_bits(), Ordering::Relaxed)
    }
    /// Garde le maximum (pour les vumètres crête). Les valeurs ≥ 0 se comparent
    /// correctement via leurs bits, donc fetch_max sur l'entier suffit.
    pub fn store_max(&self, v: f32) {
        self.0.fetch_max(v.max(0.0).to_bits(), Ordering::Relaxed);
    }
    /// Lit et remet à zéro (l'interface "consomme" la crête depuis sa dernière image).
    pub fn take(&self) -> f32 {
        f32::from_bits(self.0.swap(0, Ordering::Relaxed))
    }
}

pub struct BandParams {
    enabled: AtomicBool,
    kind: AtomicU32,
    freq: AtomicF32,
    gain_db: AtomicF32,
    q: AtomicF32,
}

impl BandParams {
    fn new(s: BandSettings) -> Self {
        BandParams {
            enabled: AtomicBool::new(s.enabled),
            kind: AtomicU32::new(s.kind.to_u32()),
            freq: AtomicF32::new(s.freq),
            gain_db: AtomicF32::new(s.gain_db),
            q: AtomicF32::new(s.q),
        }
    }

    pub fn load(&self) -> BandSettings {
        BandSettings {
            enabled: self.enabled.load(Ordering::Relaxed),
            kind: FilterKind::from_u32(self.kind.load(Ordering::Relaxed)),
            freq: self.freq.load(),
            gain_db: self.gain_db.load(),
            q: self.q.load(),
        }
    }

    fn store(&self, s: &BandSettings) {
        self.enabled.store(s.enabled, Ordering::Relaxed);
        self.kind.store(s.kind.to_u32(), Ordering::Relaxed);
        self.freq.store(s.freq);
        self.gain_db.store(s.gain_db);
        self.q.store(s.q);
    }
}

/// Tous les réglages d'une piste (casque, micro…).
pub struct StripParams {
    bands: [BandParams; NB_BANDS],
    /// Incrémenté à chaque changement d'EQ : le thread audio recalcule
    /// les coefficients seulement quand ce numéro change.
    eq_version: AtomicU64,
    pub eq_bypass: AtomicBool,
    pub gain_db: AtomicF32,
    pub muted: AtomicBool,
    /// Pour une entrée : vers quels bus elle est envoyée.
    pub routes: [AtomicBool; NB_BUSES],
    pub peak_in: [AtomicF32; 2],
    pub peak_out: [AtomicF32; 2],
}

impl StripParams {
    pub fn new(bands: [BandSettings; NB_BANDS]) -> Self {
        StripParams {
            bands: bands.map(BandParams::new),
            eq_version: AtomicU64::new(1),
            eq_bypass: AtomicBool::new(false),
            gain_db: AtomicF32::new(0.0),
            muted: AtomicBool::new(false),
            routes: Default::default(),
            peak_in: Default::default(),
            peak_out: Default::default(),
        }
    }

    pub fn set_band(&self, i: usize, s: &BandSettings) {
        self.bands[i].store(s);
        self.eq_version.fetch_add(1, Ordering::Release);
    }

    pub fn bump_eq(&self) {
        self.eq_version.fetch_add(1, Ordering::Release);
    }

    pub fn eq_version(&self) -> u64 {
        self.eq_version.load(Ordering::Acquire)
    }

    pub fn band(&self, i: usize) -> BandSettings {
        self.bands[i].load()
    }

    #[inline]
    pub fn route(&self, bus: usize) -> bool {
        self.routes[bus].load(Ordering::Relaxed)
    }
}
