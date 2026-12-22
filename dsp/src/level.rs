//! Voix régulière : remonte les murmures et retient les cris, pour que les autres t'entendent
//! toujours à peu près au même niveau.
//!
//! On suit le niveau de la voix, on calcule de combien il s'écarte de la cible, et on corrige
//! une partie de cet écart : vite quand il faut baisser, doucement quand il faut remonter.

/// Niveau visé (efficace, en dB sous le maximum) : celui d'une voix posée.
const TARGET_DB: f32 = -20.0;
/// En dessous, ce n'est plus de la voix : on ne remonte pas le silence de la pièce.
const FLOOR_DB: f32 = -52.0;
/// Baisse maximale. La remontée maximale, elle, dépend de l'intensité.
const MAX_CUT_DB: f32 = 24.0;
/// Le gain visé est recalculé tous les `STEP` échantillons (le logarithme coûte cher).
const STEP: u32 = 16;

pub struct Leveler {
    /// Puissance lissée de la voix.
    power: f32,
    gain_db: f32,
    /// Le même gain, en multiplicateur, et celui qu'on applique (il le rejoint sans à-coup).
    target: f32,
    gain: f32,
    count: u32,
    attack: f32,
    release: f32,
    down: f32,
    up: f32,
    rest: f32,
    glide: f32,
}

impl Leveler {
    pub fn new(sr: f32) -> Self {
        let per_sample = |secs: f32| 1.0 - (-1.0 / (secs * sr)).exp();
        let per_step = |secs: f32| 1.0 - (-(STEP as f32) / (secs * sr)).exp();
        Leveler {
            power: 0.0,
            gain_db: 0.0,
            target: 1.0,
            gain: 1.0,
            count: 0,
            attack: per_sample(0.005),
            release: per_sample(0.120),
            down: per_step(0.010),
            up: per_step(0.250),
            rest: per_step(2.0),
            glide: per_sample(0.002),
        }
    }

    pub fn reset(&mut self) {
        (self.power, self.gain_db, self.count) = (0.0, 0.0, 0);
        (self.target, self.gain) = (1.0, 1.0);
    }

    /// `amount` : 0 = correction légère, 1 = tout au même niveau.
    #[inline]
    pub fn process(&mut self, x: f32, amount: f32) -> f32 {
        let p = x * x;
        self.power += (p - self.power) * if p > self.power { self.attack } else { self.release };
        if self.count == 0 {
            self.count = STEP;
            let level = 10.0 * (self.power + 1e-12).log10();
            let (want, speed) = if level < FLOOR_DB {
                // Entre deux phrases : on revient lentement à la normale.
                (0.0, self.rest)
            } else {
                let ratio = 0.4 + 0.5 * amount;
                let max_boost = 6.0 + 12.0 * amount;
                let want = ((TARGET_DB - level) * ratio).clamp(-MAX_CUT_DB, max_boost);
                (want, if want < self.gain_db { self.down } else { self.up })
            };
            self.gain_db += (want - self.gain_db) * speed;
            self.target = 10f32.powf(self.gain_db / 20.0);
        }
        self.count -= 1;
        self.gain += (self.target - self.gain) * self.glide;
        soft_limit(x * self.gain)
    }
}

/// Transparent jusqu'à 0,7, puis arrondit sans jamais dépasser 0,97 : un cri soudain ne sature pas.
#[inline]
fn soft_limit(x: f32) -> f32 {
    const KNEE: f32 = 0.7;
    const ROOM: f32 = 0.27;
    let a = x.abs();
    if a <= KNEE {
        x
    } else {
        (KNEE + ROOM * ((a - KNEE) / ROOM).tanh()).copysign(x)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::PI;

    const SR: f32 = 48_000.0;

    /// Un son tenu à `db` (crête), pendant `secs` secondes.
    fn tone(l: &mut Leveler, db: f32, secs: f32, amount: f32) -> Vec<f32> {
        let a = 10f32.powf(db / 20.0);
        (0..(secs * SR) as usize)
            .map(|i| l.process((2.0 * PI * 180.0 * i as f32 / SR).sin() * a, amount))
            .collect()
    }

    fn rms_db(x: &[f32]) -> f32 {
        10.0 * (x.iter().map(|v| v * v).sum::<f32>() / x.len() as f32).log10()
    }

    fn settled(x: &[f32]) -> f32 {
        rms_db(&x[x.len() * 3 / 4..])
    }

    #[test]
    fn whisper_and_shout_end_up_close() {
        for (amount, max_gap) in [(0.0, 20.0), (0.6, 12.0), (1.0, 7.0)] {
            let mut l = Leveler::new(SR);
            let low = settled(&tone(&mut l, -36.0, 3.0, amount));
            let high = settled(&tone(&mut l, -4.0, 1.0, amount));
            println!("intensité {amount} : murmure {low:.1} dB, cri {high:.1} dB");
            assert!(high - low < max_gap, "écart {}", high - low);
            assert!(high > low, "un cri reste plus fort qu'un murmure");
        }
    }

    #[test]
    fn silence_is_not_boosted() {
        let mut l = Leveler::new(SR);
        tone(&mut l, -30.0, 2.0, 1.0);
        let out = tone(&mut l, -60.0, 8.0, 1.0);
        assert!(settled(&out) < -60.0, "{}", settled(&out));
    }

    #[test]
    fn sudden_shout_never_clips() {
        let mut l = Leveler::new(SR);
        // Murmure (gain au plus haut), puis un cri au maximum.
        tone(&mut l, -36.0, 3.0, 1.0);
        let out = tone(&mut l, 0.0, 0.5, 1.0);
        assert!(out.iter().all(|v| v.is_finite() && v.abs() < 0.98));
    }
}
