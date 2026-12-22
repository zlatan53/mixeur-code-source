//! Couper le micro d'une touche, même en jeu et même quand la fenêtre de Mixeur est cachée.
//!
//! C'est le fil des raccourcis qui coupe : il écrit directement dans la mémoire partagée avec
//! l'APO, sans attendre l'interface (cachée, elle ne tourne presque plus). L'interface suit
//! ensuite, grâce au compteur `turns`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use crate::overlay::Overlay;
use crate::system::{self, ApoLink, Flow};

struct Inner {
    muted: AtomicBool,
    /// Augmente à chaque appui sur la touche.
    turns: AtomicU32,
    overlay: Overlay,
}

/// Clonable : l'interface et le fil des raccourcis s'en servent tous les deux.
#[derive(Clone)]
pub struct MicSwitch(Arc<Inner>);

impl MicSwitch {
    /// `badge` : garder le petit signe à l'écran tant que le micro est coupé.
    pub fn new(badge: bool) -> MicSwitch {
        MicSwitch(Arc::new(Inner {
            muted: AtomicBool::new(false),
            turns: AtomicU32::new(0),
            overlay: Overlay::start(badge),
        }))
    }

    /// La touche : coupe ou rouvre tous les micros branchés sur Mixeur.
    pub fn toggle(&self) {
        // Relue à chaque fois : un casque a pu être branché depuis le lancement.
        let mics: Vec<String> = system::list_endpoints()
            .into_iter()
            .filter(|e| e.installed && e.flow == Flow::Capture)
            .map(|e| e.guid)
            .collect();
        if mics.is_empty() {
            self.clear();
            self.0.overlay.no_mic();
            return;
        }
        let muted = !self.0.muted.load(Ordering::SeqCst);
        self.0.muted.store(muted, Ordering::SeqCst);
        self.0.turns.fetch_add(1, Ordering::SeqCst);
        for guid in &mics {
            if let Ok(l) = ApoLink::open(guid) {
                l.block().muted.store(muted as u32, Ordering::Relaxed);
            }
            // Aucune appli n'écoute encore ce micro : l'APO lira ce fichier en démarrant.
            if let Some(mut s) = system::load_apo_settings(guid) {
                s.apo.muted = muted;
                system::save_apo_settings(guid, &s);
            }
        }
        self.0.overlay.set(muted, true);
    }

    /// Le nouvel état, si la touche a servi depuis `seen`.
    pub fn changed(&self, seen: &mut u32) -> Option<bool> {
        let turns = self.0.turns.load(Ordering::SeqCst);
        if turns == *seen {
            return None;
        }
        *seen = turns;
        Some(self.0.muted.load(Ordering::SeqCst))
    }

    /// Le micro a peut-être été coupé depuis l'interface. Si la touche vient de servir
    /// (`seen` est en retard), c'est elle qui a raison.
    pub fn follow(&self, muted: bool, seen: u32) {
        if self.0.turns.load(Ordering::SeqCst) == seen
            && self.0.muted.swap(muted, Ordering::SeqCst) != muted
        {
            self.0.overlay.set(muted, false);
        }
    }

    /// Plus aucun micro branché sur Mixeur.
    pub fn clear(&self) {
        self.0.muted.store(false, Ordering::SeqCst);
        self.0.overlay.set(false, false);
    }

    pub fn set_badge(&self, on: bool) {
        self.0.overlay.set_badge(on);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_key_wins_over_a_late_interface() {
        let m = MicSwitch::new(false);
        let mut seen = 0;
        assert_eq!(m.changed(&mut seen), None);
        // La touche a servi, l'interface ne le sait pas encore et croit le micro ouvert.
        m.0.muted.store(true, Ordering::SeqCst);
        m.0.turns.fetch_add(1, Ordering::SeqCst);
        m.follow(false, seen);
        assert_eq!(m.changed(&mut seen), Some(true));
        assert_eq!(m.changed(&mut seen), None);
        // À jour, elle peut le rouvrir.
        m.follow(false, seen);
        assert!(!m.0.muted.load(Ordering::SeqCst));
    }
}
