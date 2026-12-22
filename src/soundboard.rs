//! Soundboard : chargement des sons (MP3, WAV, OGG, FLAC, M4A…) et lecture temps réel.
//!
//! Chaque son est décodé une fois pour toutes en stéréo 48 kHz et partagé (`Arc`) entre
//! deux lecteurs : celui qui alimente le micro (via l'APO) et celui de ton casque
//! (pour t'entendre). Chacun avance à son propre rythme.

use std::path::Path;
use std::sync::Arc;

use crate::lang::tr;
use crate::trf;

use anyhow::{Context, Result, anyhow};
use ringbuf::traits::{Consumer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};

pub const RATE: u32 = 48_000;

/// Un son prêt à jouer, en 16 bits : deux fois moins de mémoire qu'en f32 (une chanson de
/// 2 min passe de ~50 à ~25 Mo), sans différence audible pour une soundboard.
pub type Clip = Arc<Vec<[i16; 2]>>;

pub fn to_clip(frames: Vec<[f32; 2]>) -> Clip {
    let q = |x: f32| (x.clamp(-1.0, 1.0) * 32767.0).round() as i16;
    Arc::new(frames.into_iter().map(|[l, r]| [q(l), q(r)]).collect())
}

/// Décode un fichier audio entier en stéréo 48 kHz.
pub fn decode(path: &Path) -> Result<Vec<[f32; 2]>> {
    use symphonia::core::codecs::audio::AudioDecoderOptions;
    use symphonia::core::errors::Error;
    use symphonia::core::formats::TrackType;
    use symphonia::core::formats::probe::Hint;
    use symphonia::core::io::MediaSourceStream;

    let file = std::fs::File::open(path).with_context(|| trf!("ouverture de {}", format_args!("{path:?}")))?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let mut format = symphonia::default::get_probe()
        .probe(&hint, mss, Default::default(), Default::default())
        .map_err(|e| anyhow!(trf!("format non reconnu ({})", e)))?;
    let track = format
        .default_track(TrackType::Audio)
        .ok_or_else(|| anyhow!(tr("pas de piste audio")))?;
    let track_id = track.id;
    let params = track
        .codec_params
        .as_ref()
        .and_then(|p| p.audio())
        .ok_or_else(|| anyhow!(tr("piste audio illisible")))?;
    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(params, &AudioDecoderOptions::default())
        .map_err(|e| anyhow!(trf!("codec non pris en charge ({})", e)))?;

    let mut out: Vec<[f32; 2]> = Vec::new();
    let mut rate = 0u32;
    let mut tmp: Vec<f32> = Vec::new();
    loop {
        let packet = match format.next_packet() {
            Ok(Some(p)) => p,
            Ok(None) => break,
            Err(Error::IoError(_)) => break,
            Err(e) => return Err(anyhow!(trf!("lecture ({})", e))),
        };
        if packet.track_id != track_id {
            continue;
        }
        match decoder.decode(&packet) {
            Ok(buf) => {
                rate = buf.spec().rate();
                let ch = buf.spec().channels().count().max(1);
                tmp.resize(buf.samples_interleaved(), 0.0);
                buf.copy_to_slice_interleaved(&mut tmp);
                for f in tmp.chunks_exact(ch) {
                    out.push(if ch == 1 { [f[0], f[0]] } else { [f[0], f[1]] });
                }
            }
            Err(Error::DecodeError(_)) => continue,
            Err(_) => break,
        }
    }
    if out.is_empty() {
        return Err(anyhow!(tr("fichier vide")));
    }
    Ok(resample(&out, rate.max(1), RATE))
}

/// Conversion de fréquence hors temps réel (interpolation linéaire, largement suffisant
/// pour des sons de soundboard).
pub fn resample(src: &[[f32; 2]], from: u32, to: u32) -> Vec<[f32; 2]> {
    if from == to || src.len() < 2 {
        return src.to_vec();
    }
    let step = from as f64 / to as f64;
    let n = ((src.len() - 1) as f64 / step) as usize;
    (0..n)
        .map(|i| {
            let pos = i as f64 * step;
            let k = pos as usize;
            let t = (pos - k as f64) as f32;
            let (a, b) = (src[k], src[(k + 1).min(src.len() - 1)]);
            [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t]
        })
        .collect()
}

// ───────────────────────── lecture ─────────────────────────

pub enum Cmd {
    Play { id: u64, clip: Clip, gain: f32 },
    Stop(u64),
    StopAll,
}

struct Voice {
    id: u64,
    clip: Clip,
    pos: usize,
    gain: f32,
}

/// Un lecteur, côté audio : reçoit des commandes sans verrou et mixe les sons en cours.
pub struct Player {
    cmds: HeapCons<Cmd>,
    voices: Vec<Voice>,
}

/// Côté interface : envoie les commandes à un lecteur.
pub struct Remote {
    prod: HeapProd<Cmd>,
}

pub fn player() -> (Remote, Player) {
    let (prod, cons) = HeapRb::<Cmd>::new(64).split();
    (
        Remote { prod },
        Player {
            cmds: cons,
            voices: Vec::with_capacity(32),
        },
    )
}

impl Remote {
    pub fn send(&mut self, cmd: Cmd) {
        let _ = self.prod.try_push(cmd);
    }
}

impl Player {
    fn poll(&mut self) {
        while let Some(cmd) = self.cmds.try_pop() {
            match cmd {
                Cmd::Play { id, clip, gain } => {
                    if self.voices.len() < self.voices.capacity() {
                        self.voices.push(Voice {
                            id,
                            clip,
                            pos: 0,
                            gain,
                        });
                    }
                }
                Cmd::Stop(id) => self.voices.retain(|v| v.id != id),
                Cmd::StopAll => self.voices.clear(),
            }
        }
    }

    pub fn is_playing(&self) -> bool {
        !self.voices.is_empty()
    }

    /// Prend en compte les commandes sans jouer (personne n'écoute en ce moment).
    pub fn drop_all(&mut self) {
        self.poll();
        self.voices.clear();
    }

    /// Additionne les sons en cours dans `out`, multipliés par `gain`.
    pub fn render_add(&mut self, out: &mut [[f32; 2]], gain: f32) {
        self.poll();
        for v in self.voices.iter_mut() {
            let g = v.gain * gain / 32768.0;
            let rest = &v.clip[v.pos..];
            let n = rest.len().min(out.len());
            for (o, s) in out.iter_mut().zip(&rest[..n]) {
                o[0] += s[0] as f32 * g;
                o[1] += s[1] as f32 * g;
            }
            v.pos += n;
        }
        self.voices.retain(|v| v.pos < v.clip.len());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resample_keeps_duration() {
        let src = vec![[0.5f32, 0.5]; 44_100];
        let out = resample(&src, 44_100, 48_000);
        assert!((out.len() as i64 - 48_000).abs() < 3);
        assert!((out[1000][0] - 0.5).abs() < 1e-6);
    }

    #[test]
    fn player_mixes_and_finishes() {
        let (mut remote, mut p) = player();
        remote.send(Cmd::Play {
            id: 1,
            clip: to_clip(vec![[1.0, 1.0]; 100]),
            gain: 0.5,
        });
        let mut out = vec![[0.0f32; 2]; 60];
        p.render_add(&mut out, 1.0);
        assert!((out[59][0] - 0.5).abs() < 1e-3);
        let mut out = vec![[0.0f32; 2]; 60];
        p.render_add(&mut out, 1.0);
        assert!((out[39][0] - 0.5).abs() < 1e-3);
        assert_eq!(out[40][0], 0.0);
        assert!(!p.is_playing());
    }
}
