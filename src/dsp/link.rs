//! Un "lien" relie une entrée à un bus de sortie à travers un tampon circulaire.
//!
//! Côté sortie, il **rééchantillonne en continu** (interpolation d'Hermite, 4 points) :
//!  - ça convertit les fréquences (ex. VB-Cable à 44,1 kHz → casque à 48 kHz) ;
//!  - ça corrige la dérive d'horloge entre les deux périphériques en ajustant
//!    très légèrement le ratio (±0,3 % max), au lieu de jeter des trames (pas de clics).

use ringbuf::HeapCons;
use ringbuf::traits::{Consumer, Observer};

pub struct Link {
    cons: HeapCons<[f32; 2]>,
    /// Les 4 dernières trames lues : x[-1], x[0], x[1], x[2]. On interpole entre x[0] et x[1].
    hist: [[f32; 2]; 4],
    frac: f64,
    /// Ratio nominal = fréquence d'entrée / fréquence de sortie.
    nominal: f64,
    target: usize,
    /// Niveau moyen du tampon (lissé : l'entrée arrive par paquets, en dents de scie).
    fill_avg: f64,
    primed: bool,
}

#[inline]
fn hermite(xm1: f32, x0: f32, x1: f32, x2: f32, t: f32) -> f32 {
    let c1 = 0.5 * (x1 - xm1);
    let c2 = xm1 - 2.5 * x0 + 2.0 * x1 - 0.5 * x2;
    let c3 = 0.5 * (x2 - xm1) + 1.5 * (x0 - x1);
    ((c3 * t + c2) * t + c1) * t + x0
}

impl Link {
    pub fn new(
        cons: HeapCons<[f32; 2]>,
        in_rate: u32,
        out_rate: u32,
        target_frames: usize,
    ) -> Self {
        Link {
            cons,
            hist: [[0.0; 2]; 4],
            frac: 0.0,
            nominal: in_rate as f64 / out_rate as f64,
            target: target_frames.max(32),
            fill_avg: 0.0,
            primed: false,
        }
    }

    /// Vide le tampon (route coupée : on ne veut pas rejouer du vieux son plus tard).
    pub fn flush(&mut self) {
        let n = self.cons.occupied_len();
        if n > 0 {
            self.cons.skip(n);
        }
        self.primed = false;
    }

    #[inline]
    fn pull(&mut self) -> bool {
        match self.cons.try_pop() {
            Some(f) => {
                self.hist = [self.hist[1], self.hist[2], self.hist[3], f];
                true
            }
            None => false,
        }
    }

    /// Mixe (additionne) `out.len()` trames rééchantillonnées dans `out`.
    /// Retourne `false` si le tampon s'est vidé en cours de route (un "trou").
    pub fn render_add(&mut self, out: &mut [[f32; 2]]) -> bool {
        let queued = self.cons.occupied_len();
        if !self.primed {
            // On attend d'avoir la latence visée en réserve avant de jouer.
            if queued < self.target {
                return true;
            }
            self.primed = true;
            self.fill_avg = queued as f64;
            self.frac = 0.0;
        }
        if queued > self.target * 4 {
            // Gros retard (la sortie a calé) : on revient d'un coup près de la cible.
            self.cons.skip(queued - self.target);
            self.fill_avg = self.target as f64;
        }

        // Asservissement : tampon trop plein → on lit un poil plus vite, et inversement.
        self.fill_avg += (self.cons.occupied_len() as f64 - self.fill_avg) * 0.02;
        let err = (self.fill_avg - self.target as f64) / self.target as f64;
        let ratio = self.nominal * (1.0 + (err * 0.002).clamp(-0.003, 0.003));

        for o in out.iter_mut() {
            let t = self.frac as f32;
            let h = &self.hist;
            o[0] += hermite(h[0][0], h[1][0], h[2][0], h[3][0], t);
            o[1] += hermite(h[0][1], h[1][1], h[2][1], h[3][1], t);
            self.frac += ratio;
            while self.frac >= 1.0 {
                self.frac -= 1.0;
                if !self.pull() {
                    self.primed = false;
                    return false;
                }
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ringbuf::HeapRb;
    use ringbuf::traits::{Producer, Split};

    /// Même fréquence, entrée par paquets de 480 : aucun trou sur 10 s, latence stable.
    #[test]
    fn same_rate_with_packet_jitter_is_stable() {
        let (mut prod, cons) = HeapRb::<[f32; 2]>::new(48_000).split();
        let mut link = Link::new(cons, 48_000, 48_000, 1440);
        let mut out = vec![[0.0f32; 2]; 480];
        let mut holes = 0;
        for k in 0..1000 {
            // L'entrée pousse 480 trames toutes les 10 ms, la sortie lit 480 trames aussi,
            // mais décalée de 5 ms : le tampon fait des dents de scie.
            if k % 2 == 0 {
                prod.push_slice(&[[0.1, 0.1]; 480]);
            }
            if k % 2 == 1 && !link.render_add(&mut out) {
                holes += 1;
            }
        }
        assert!(holes <= 1, "trous : {holes}");
        let q = link.cons.occupied_len();
        assert!(q > 600 && q < 3000, "latence partie en vrille : {q}");
    }

    /// 44,1 kHz vers 48 kHz : la sortie consomme bien 44 100 trames d'entrée par seconde.
    #[test]
    fn converts_44k1_to_48k() {
        let (mut prod, cons) = HeapRb::<[f32; 2]>::new(96_000).split();
        let mut link = Link::new(cons, 44_100, 48_000, 2000);
        prod.push_slice(&vec![[0.2, 0.2]; 2000]);
        let mut out = vec![[0.0f32; 2]; 480];
        let mut pushed = 2000usize;
        for _ in 0..100 {
            prod.push_slice(&vec![[0.2, 0.2]; 441]);
            pushed += 441;
            out.fill([0.0; 2]);
            assert!(link.render_add(&mut out));
        }
        let consumed = pushed - link.cons.occupied_len();
        // 1 s de sortie à 48 kHz ≈ 44 100 trames d'entrée (± l'asservissement).
        assert!(
            (consumed as i64 - 44_100).abs() < 300,
            "consommé : {consumed}"
        );
        assert!((out[100][0] - 0.2).abs() < 1e-4);
    }
}
