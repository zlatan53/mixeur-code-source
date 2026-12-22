//! Le moteur audio, façon console de mixage :
//!
//!   entrée 1 ─ EQ/gain ─┬─ lien ─┐
//!   entrée 2 ─ EQ/gain ─┼─ lien ─┼─► bus A1 ─ EQ/gain ─► casque
//!   entrée 3 ─ EQ/gain ─┴─ lien ─┘   bus A2 …           bus B1 → câble virtuel
//!
//! Chaque entrée traite son son une seule fois, puis le pousse dans un tampon par
//! bus où elle est routée. Chaque bus (= un flux de sortie) tire de ses tampons via
//! un `Link` qui rééchantillonne (fréquences différentes + dérive d'horloge), mixe,
//! applique son propre EQ et envoie à la carte son.
//!
//! Rien n'alloue ni ne se verrouille dans les callbacks audio.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, anyhow};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{
    BufferSize, Device, FromSample, SampleFormat, SizedSample, Stream, StreamConfig,
    SupportedStreamConfig,
};
use ringbuf::traits::{Producer, Split};
use ringbuf::{HeapProd, HeapRb};

use crate::lang::tr;
use crate::trf;
use crate::dsp::chain::Chain;
use crate::dsp::link::Link;
use crate::dsp::params::{NB_BUSES, StripParams};

/// Fréquence interne des bus. WASAPI convertit vers le format réel de chaque carte.
pub const ENGINE_RATE: u32 = 48_000;

#[derive(Clone, Debug, PartialEq)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
}

#[derive(Default, Clone)]
pub struct DeviceList {
    /// Micros, câbles virtuels… et la capture "loopback" des sorties.
    pub inputs: Vec<DeviceInfo>,
    pub outputs: Vec<DeviceInfo>,
    pub default_input: Option<String>,
    pub default_output: Option<String>,
}

impl DeviceList {
    pub fn find_input(&self, needle: &str) -> Option<String> {
        self.inputs
            .iter()
            .find(|d| d.name.contains(needle))
            .map(|d| d.id.clone())
    }
    pub fn find_output(&self, needle: &str) -> Option<String> {
        self.outputs
            .iter()
            .find(|d| d.name.contains(needle))
            .map(|d| d.id.clone())
    }
}

pub fn list_devices() -> DeviceList {
    let host = cpal::default_host();
    let mut list = DeviceList::default();
    let id_of = |d: &Device| d.id().ok().map(|id| id.to_string());

    list.default_input = host.default_input_device().as_ref().and_then(id_of);
    list.default_output = host.default_output_device().as_ref().and_then(id_of);

    let Ok(devices) = host.devices() else {
        return list;
    };
    let mut loopbacks = Vec::new();
    for d in devices {
        let Some(id) = id_of(&d) else { continue };
        let name = d.to_string();
        if d.supports_input() {
            list.inputs.push(DeviceInfo {
                id: id.clone(),
                name: name.clone(),
            });
        }
        if d.supports_output() {
            list.outputs.push(DeviceInfo {
                id: id.clone(),
                name: name.clone(),
            });
            // Avec WASAPI, ouvrir une sortie en entrée = capturer ce qu'elle joue.
            loopbacks.push(DeviceInfo {
                id,
                name: trf!("Capture de sortie · {}", name),
            });
        }
    }
    list.inputs.extend(loopbacks);
    list
}

/// Une tranche telle que le moteur la voit : un périphérique (ou aucun) + ses réglages.
pub struct ChannelSpec {
    pub name: String,
    pub device: Option<String>,
    pub params: Arc<StripParams>,
}

/// État partagé avec l'interface.
#[derive(Default)]
pub struct EngineStatus {
    pub errors: Mutex<Vec<String>>,
    pub underruns: AtomicU64,
}

impl EngineStatus {
    fn error(&self, msg: String) {
        if let Ok(mut e) = self.errors.lock() {
            if !e.contains(&msg) {
                e.push(msg);
            }
        }
    }
}

/// Le moteur qui tourne. Le détruire (drop) arrête tous les flux.
pub struct Engine {
    _streams: Vec<Stream>,
    pub status: Arc<EngineStatus>,
    pub active_streams: usize,
    pub latency_ms: f32,
}

pub fn find_device(id: &str) -> anyhow::Result<Device> {
    let host = cpal::default_host();
    let parsed = id
        .parse()
        .map_err(|_| anyhow!(tr("identifiant de périphérique invalide")))?;
    host.device_by_id(&parsed)
        .context(tr("périphérique introuvable (débranché ?)"))
}

struct OpenedInput {
    device: Device,
    config: SupportedStreamConfig,
}

/// Démarre tout ce qui peut l'être. Un périphérique en erreur n'empêche pas les autres
/// de tourner : l'erreur est simplement remontée dans `status.errors`.
pub fn start(inputs: &[ChannelSpec], buses: &[ChannelSpec], latency_ms: f32) -> Engine {
    let status = Arc::new(EngineStatus::default());
    let mut streams = Vec::new();

    // 1. Ouvrir les entrées (format natif obligatoire en capture WASAPI).
    let opened: Vec<Option<OpenedInput>> = inputs
        .iter()
        .map(|ch| {
            let id = ch.device.as_ref()?;
            let res = find_device(id).and_then(|device| {
                let config = device
                    .default_input_config()
                    .or_else(|_| device.default_output_config())
                    .context(tr("format d'entrée introuvable"))?;
                Ok(OpenedInput { device, config })
            });
            res.map_err(|e| status.error(format!("{} : {e:#}", ch.name)))
                .ok()
        })
        .collect();

    // 2. Un tampon + un lien pour chaque couple (entrée ouverte, bus avec périphérique).
    let mut producers: Vec<Vec<Option<HeapProd<[f32; 2]>>>> = (0..inputs.len())
        .map(|_| (0..NB_BUSES).map(|_| None).collect())
        .collect();
    let mut bus_links: Vec<Vec<(Arc<StripParams>, usize, Link)>> =
        (0..buses.len()).map(|_| Vec::new()).collect();

    for (b, bus) in buses.iter().enumerate().take(NB_BUSES) {
        if bus.device.is_none() {
            continue;
        }
        for (i, input) in opened.iter().enumerate() {
            let Some(input) = input else { continue };
            let in_rate = input.config.sample_rate();
            let target = ((latency_ms / 1000.0) * ENGINE_RATE as f32) as usize;
            let target_in = (target as u64 * in_rate as u64 / ENGINE_RATE as u64) as usize;
            let (prod, cons) =
                HeapRb::<[f32; 2]>::new(in_rate as usize / 2 + target_in * 4).split();
            producers[i][b] = Some(prod);
            bus_links[b].push((
                inputs[i].params.clone(),
                b,
                Link::new(cons, in_rate, ENGINE_RATE, target_in),
            ));
        }
    }

    // 3. Les bus (flux de sortie).
    for (b, (bus, links)) in buses.iter().zip(bus_links).enumerate() {
        let Some(id) = &bus.device else { continue };
        let res = find_device(id)
            .and_then(|dev| build_bus(&dev, bus.params.clone(), links, &status, &bus.name));
        match res {
            Ok(s) => streams.push(s),
            Err(e) => status.error(format!(
                "{} ({}) : {e:#}",
                bus.name,
                crate::dsp::params::BUS_LABELS[b]
            )),
        }
    }

    // 4. Les entrées.
    for ((ch, input), prods) in inputs.iter().zip(opened).zip(producers) {
        let Some(input) = input else { continue };
        let res = build_input_any(&input, ch.params.clone(), prods, &status, &ch.name);
        match res {
            Ok(s) => streams.push(s),
            Err(e) => status.error(format!("{} : {e:#}", ch.name)),
        }
    }

    for s in &streams {
        if let Err(e) = s.play() {
            status.error(trf!("démarrage d'un flux : {}", e));
        }
    }

    Engine {
        active_streams: streams.len(),
        _streams: streams,
        status,
        latency_ms,
    }
}

fn error_handler(status: &Arc<StreamStatusRef>) -> impl FnMut(cpal::Error) + Send + 'static {
    let status = status.clone();
    move |err| {
        // Un "xrun" (micro-décrochage, fréquent au démarrage) n'est pas une panne.
        if matches!(err.kind(), cpal::ErrorKind::Xrun) {
            status.0.underruns.fetch_add(1, Ordering::Relaxed);
            return;
        }
        status.0.error(format!("{} : {err}", status.1));
    }
}

/// Le statut global + le nom de la tranche, pour des messages d'erreur lisibles.
struct StreamStatusRef(Arc<EngineStatus>, String);

fn build_input_any(
    input: &OpenedInput,
    params: Arc<StripParams>,
    prods: Vec<Option<HeapProd<[f32; 2]>>>,
    status: &Arc<EngineStatus>,
    name: &str,
) -> anyhow::Result<Stream> {
    let config = StreamConfig {
        channels: input.config.channels(),
        sample_rate: input.config.sample_rate(),
        buffer_size: BufferSize::Default,
    };
    let st = Arc::new(StreamStatusRef(status.clone(), name.to_owned()));
    match input.config.sample_format() {
        SampleFormat::F32 => build_input::<f32>(&input.device, &config, params, prods, &st),
        SampleFormat::I16 => build_input::<i16>(&input.device, &config, params, prods, &st),
        SampleFormat::I32 => build_input::<i32>(&input.device, &config, params, prods, &st),
        other => Err(anyhow!(trf!("format d'entrée non géré : {}", other))),
    }
}

fn build_input<T>(
    device: &Device,
    config: &StreamConfig,
    params: Arc<StripParams>,
    mut prods: Vec<Option<HeapProd<[f32; 2]>>>,
    status: &Arc<StreamStatusRef>,
) -> anyhow::Result<Stream>
where
    T: SizedSample + Send + 'static,
    f32: FromSample<T>,
{
    let channels = config.channels as usize;
    let mut chain = Chain::new(params.clone(), config.sample_rate as f32);
    // Alloué une fois ici : le callback audio ne doit jamais allouer.
    let mut scratch: Vec<[f32; 2]> = Vec::with_capacity(config.sample_rate as usize);

    let stream = device.build_input_stream::<T, _, _>(
        *config,
        move |data: &[T], _| {
            scratch.clear();
            for frame in data.chunks_exact(channels).take(scratch.capacity()) {
                let l = frame[0].to_sample::<f32>();
                let r = if channels > 1 {
                    frame[1].to_sample::<f32>()
                } else {
                    l
                };
                scratch.push([l, r]);
            }
            chain.process(&mut scratch);
            for (b, prod) in prods.iter_mut().enumerate() {
                if let Some(prod) = prod {
                    if params.route(b) {
                        // Si le bus ne suit pas, le surplus est perdu (le lien recalera).
                        prod.push_slice(&scratch);
                    }
                }
            }
        },
        error_handler(status),
        None,
    )?;
    Ok(stream)
}

fn build_bus(
    device: &Device,
    params: Arc<StripParams>,
    mut links: Vec<(Arc<StripParams>, usize, Link)>,
    status: &Arc<EngineStatus>,
    name: &str,
) -> anyhow::Result<Stream> {
    // Stéréo f32 à 48 kHz : WASAPI (AUTOCONVERTPCM) convertit vers le format de la carte.
    let config = StreamConfig {
        channels: 2,
        sample_rate: ENGINE_RATE,
        buffer_size: BufferSize::Default,
    };
    let mut chain = Chain::new(params, ENGINE_RATE as f32);
    let mut mix: Vec<[f32; 2]> = vec![[0.0; 2]; ENGINE_RATE as usize];
    let st = Arc::new(StreamStatusRef(status.clone(), name.to_owned()));
    let status_cb = status.clone();

    let stream = device.build_output_stream::<f32, _, _>(
        config,
        move |data: &mut [f32], _| {
            for out in data.chunks_mut(mix.len() * 2) {
                let n = out.len() / 2;
                let block = &mut mix[..n];
                block.fill([0.0; 2]);
                for (input_params, bus, link) in links.iter_mut() {
                    if input_params.route(*bus) {
                        if !link.render_add(block) {
                            status_cb.underruns.fetch_add(1, Ordering::Relaxed);
                        }
                    } else {
                        link.flush();
                    }
                }
                chain.process(block);
                for (o, f) in out.chunks_exact_mut(2).zip(block.iter()) {
                    o[0] = f[0];
                    o[1] = f[1];
                }
            }
        },
        error_handler(&st),
        None,
    )?;
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::params::default_bands;

    /// Test manuel (vrais périphériques) : `cargo test diag -- --ignored --nocapture`
    /// Micro par défaut → sortie par défaut pendant 2 s.
    #[test]
    #[ignore]
    fn diag_default_input_to_default_output() {
        let list = list_devices();
        for d in &list.inputs {
            println!("IN  {}", d.name);
        }
        for d in &list.outputs {
            println!("OUT {}", d.name);
        }
        let mic = Arc::new(StripParams::new(default_bands()));
        mic.routes[0].store(true, Ordering::Relaxed);
        let bus = Arc::new(StripParams::new(default_bands()));
        let inputs = [ChannelSpec {
            name: "Micro".into(),
            device: list.default_input.clone(),
            params: mic.clone(),
        }];
        let buses = [
            ChannelSpec {
                name: "Sortie".into(),
                device: list.default_output.clone(),
                params: bus.clone(),
            },
            ChannelSpec {
                name: "A2".into(),
                device: None,
                params: Arc::new(StripParams::new(default_bands())),
            },
            ChannelSpec {
                name: "B1".into(),
                device: None,
                params: Arc::new(StripParams::new(default_bands())),
            },
        ];
        let engine = start(&inputs, &buses, 30.0);
        println!("flux actifs : {}", engine.active_streams);
        for _ in 0..8 {
            std::thread::sleep(std::time::Duration::from_millis(250));
            println!(
                "micro {:.4} → bus {:.4} · trous {} · erreurs {:?}",
                mic.peak_in[0].take(),
                bus.peak_out[0].take(),
                engine.status.underruns.load(Ordering::Relaxed),
                engine.status.errors.lock().unwrap(),
            );
        }
    }
}
