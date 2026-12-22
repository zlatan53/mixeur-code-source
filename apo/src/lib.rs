//! APO Mixeur : un "Audio Processing Object" que Windows charge dans son moteur
//! audio (audiodg.exe) et à qui il confie le son d'un périphérique, bloc par bloc.
//!
//! Étape 1 : on se contente de baisser le volume de 6 dB, pour vérifier que
//! Windows charge bien notre DLL. L'EQ viendra ensuite.
//!
//! ## Pourquoi un objet COM "fait main"
//! Le moteur audio **agrège** ses APO : il crée notre objet en lui passant son propre
//! objet "externe", et tous les `QueryInterface/AddRef/Release` de nos interfaces
//! doivent être redirigés vers lui. La macro `#[implement]` de windows-rs ne gère
//! pas l'agrégation (la fabrique refusait la demande, d'où « rien ne se passe »).
//! On construit donc les vtables à la main :
//!  - un `IUnknown` "non délégant" qui gère NOTRE compteur de références ;
//!  - des interfaces APO dont l'IUnknown délègue au "contrôleur" (l'objet externe
//!    si on est agrégé, sinon notre IUnknown non délégant).
//!
//! Règles d'or (on tourne DANS le moteur audio de Windows) :
//!  - `APOProcess` est temps réel : pas d'allocation, pas de verrou, pas de fichier ;
//!  - une panique ne doit jamais traverser vers Windows : tout est sous `catch_unwind`.

#![allow(non_snake_case)]

use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::io::Write;
use std::mem::offset_of;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicUsize, Ordering};

use mixeur_dsp::processor::{MAX_CHANNELS, Processor};
use mixeur_dsp::shared::{self, ApoSettings, SharedBlock};
use mixeur_dsp::streams::{self, Slot, StreamProcessor, StreamsBlock};
use windows::Win32::Media::Audio::PKEY_AudioEndpoint_GUID;
use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;

mod shm;

use windows::Win32::Foundation::{
    CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_FAIL, E_NOINTERFACE, E_OUTOFMEMORY,
    E_POINTER, HANDLE, S_FALSE, S_OK,
};
use windows::Win32::Media::Audio::Apo::*;
use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
use windows::Win32::System::Com::{CoTaskMemAlloc, IClassFactory, IClassFactory_Impl};
use windows_core::{
    BOOL, GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface, Ref, Result, implement,
};

/// Identifiant unique de notre APO (aussi utilisé par l'installateur de Mixeur).
pub const CLSID_MIXEUR_APO: GUID = GUID::from_u128(0xDB766085_8B93_42AF_BFEC_6DC2A0F6C520);

/// Le même APO, branché comme effet "de flux" : une copie par application qui joue du son,
/// avant le mélange. C'est l'égaliseur par application.
pub const CLSID_MIXEUR_STREAM_APO: GUID = GUID::from_u128(0xDB766086_8B93_42AF_BFEC_6DC2A0F6C520);

/// Nombre d'objets vivants : Windows ne décharge la DLL que quand il tombe à 0.
static LIVE_OBJECTS: AtomicUsize = AtomicUsize::new(0);

/// Petit journal hors temps réel (C:\ProgramData\Mixeur\apo.log), pour vérifier
/// depuis Mixeur ce que fait Windows avec l'APO. Le dossier est créé par l'installateur.
fn log(msg: &str) {
    let path = std::env::var("ProgramData").unwrap_or_else(|_| "C:\\ProgramData".into())
        + "\\Mixeur\\apo.log";
    // Quelques lignes à chaque son ouvert : on repart de zéro au-delà de 1 Mo.
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 1 << 20) {
        let _ = std::fs::remove_file(&path);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = writeln!(f, "{t} pid={} {msg}", std::process::id());
    }
}

/// Exécute `f` sans jamais laisser une panique remonter vers Windows.
fn guard(f: impl FnOnce() -> HRESULT) -> HRESULT {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or(E_FAIL)
}

// ═══════════════════════════════ l'objet APO ═══════════════════════════════

/// Disposition mémoire d'un objet COM : chaque "interface" est l'adresse d'un champ
/// qui contient un pointeur vers sa vtable. Windows ne voit que ces adresses.
#[repr(C)]
struct Apo {
    nd: *const IUnknown_Vtbl,
    apo: *const IAudioProcessingObject_Vtbl,
    rt: *const IAudioProcessingObjectRT_Vtbl,
    cfg: *const IAudioProcessingObjectConfiguration_Vtbl,
    fx: *const IAudioSystemEffects2_Vtbl,
    refs: AtomicU32,
    /// L'IUnknown "contrôleur" : l'objet externe de Windows si on est agrégé,
    /// sinon notre propre IUnknown non délégant. (Jamais AddRef : règle de l'agrégation.)
    outer: *mut c_void,
    channels: AtomicU32,
    sample_rate: AtomicU32,
    /// Zone partagée ouverte à `Initialize` (fermée quand l'objet est détruit).
    mapping: UnsafeCell<Option<shm::Mapping>>,
    role: Role,
}

/// Ce que fait cet objet. L'état des filtres n'est touché que par le thread temps réel pendant
/// le traitement ; `LockForProcess` le recrée hors traitement.
enum Role {
    /// Tout le son du périphérique (EFX).
    Endpoint {
        /// Réglages lus par le traitement : la zone partagée avec Mixeur, sinon `fallback`.
        params: AtomicPtr<SharedBlock>,
        /// Jamais lu directement : garde en vie ce que `params` vise au départ.
        _fallback: Box<SharedBlock>,
        processor: UnsafeCell<Processor>,
    },
    /// Une seule application (SFX).
    Stream {
        block: AtomicPtr<StreamsBlock>,
        /// Notre case dans la zone partagée, entre `LockForProcess` et `UnlockForProcess`.
        slot: AtomicPtr<Slot>,
        processor: UnsafeCell<StreamProcessor>,
    },
}

impl Role {
    fn clsid(&self) -> GUID {
        match self {
            Role::Endpoint { .. } => CLSID_MIXEUR_APO,
            Role::Stream { .. } => CLSID_MIXEUR_STREAM_APO,
        }
    }

    /// Rend la case du flux.
    fn release_slot(&self) {
        if let Role::Stream { slot, .. } = self {
            let p = slot.swap(null_mut(), Ordering::AcqRel);
            if !p.is_null() {
                unsafe { (*p).owner.store(0, Ordering::Release) };
            }
        }
    }
}

const OFF_ND: usize = offset_of!(Apo, nd);
const OFF_APO: usize = offset_of!(Apo, apo);
const OFF_RT: usize = offset_of!(Apo, rt);
const OFF_CFG: usize = offset_of!(Apo, cfg);
const OFF_FX: usize = offset_of!(Apo, fx);

/// Retrouve l'objet à partir d'un pointeur d'interface (= adresse d'un de ses champs).
unsafe fn obj<'a>(this: *mut c_void, offset: usize) -> &'a Apo {
    unsafe { &*((this as *mut u8).sub(offset) as *const Apo) }
}

fn field_ptr<T>(f: &T) -> *mut c_void {
    f as *const T as *mut c_void
}

impl Apo {
    /// Crée l'objet avec 1 référence. Retourne l'adresse de son IUnknown non délégant.
    fn create(outer: *mut c_void, stream: bool) -> *mut c_void {
        let role = if stream {
            Role::Stream {
                block: AtomicPtr::new(null_mut()),
                slot: AtomicPtr::new(null_mut()),
                processor: UnsafeCell::new(StreamProcessor::new(48_000.0)),
            }
        } else {
            // Tant que Mixeur n'est pas joignable : réglages neutres (le son passe tel quel).
            let fallback = SharedBlock::boxed();
            fallback.init(&ApoSettings::default());
            Role::Endpoint {
                params: AtomicPtr::new(&*fallback as *const SharedBlock as *mut SharedBlock),
                _fallback: fallback,
                processor: UnsafeCell::new(Processor::new(48_000.0)),
            }
        };
        let p = Box::into_raw(Box::new(Apo {
            nd: &ND_VTBL,
            apo: &APO_VTBL,
            rt: &RT_VTBL,
            cfg: &CFG_VTBL,
            fx: &FX_VTBL,
            refs: AtomicU32::new(1),
            outer: null_mut(),
            channels: AtomicU32::new(2),
            sample_rate: AtomicU32::new(48_000),
            mapping: UnsafeCell::new(None),
            role,
        }));
        LIVE_OBJECTS.fetch_add(1, Ordering::SeqCst);
        unsafe {
            let nd = field_ptr(&(*p).nd);
            (*p).outer = if outer.is_null() { nd } else { outer };
            nd
        }
    }
}

impl Drop for Apo {
    fn drop(&mut self) {
        self.role.release_slot();
        LIVE_OBJECTS.fetch_sub(1, Ordering::SeqCst);
        log("APO détruit");
    }
}

// ── IUnknown non délégant : identité et durée de vie de NOTRE objet ──

unsafe extern "system" fn nd_query(
    this: *mut c_void,
    iid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if iid.is_null() || ppv.is_null() {
        return E_POINTER;
    }
    unsafe {
        *ppv = null_mut();
        let s = obj(this, OFF_ND);
        let iid = *iid;
        let p = if iid == IUnknown::IID {
            field_ptr(&s.nd)
        } else if iid == IAudioProcessingObject::IID {
            field_ptr(&s.apo)
        } else if iid == IAudioProcessingObjectRT::IID {
            field_ptr(&s.rt)
        } else if iid == IAudioProcessingObjectConfiguration::IID {
            field_ptr(&s.cfg)
        } else if iid == IAudioSystemEffects::IID || iid == IAudioSystemEffects2::IID {
            field_ptr(&s.fx)
        } else {
            return E_NOINTERFACE;
        };
        // AddRef via l'interface rendue : délégué au contrôleur, sauf pour l'IUnknown non délégant.
        let vt = *(p as *const *const IUnknown_Vtbl);
        ((*vt).AddRef)(p);
        *ppv = p;
    }
    S_OK
}

unsafe extern "system" fn nd_addref(this: *mut c_void) -> u32 {
    unsafe { obj(this, OFF_ND).refs.fetch_add(1, Ordering::SeqCst) + 1 }
}

unsafe extern "system" fn nd_release(this: *mut c_void) -> u32 {
    unsafe {
        let s = obj(this, OFF_ND);
        let n = s.refs.fetch_sub(1, Ordering::SeqCst) - 1;
        if n == 0 {
            drop(Box::from_raw(s as *const Apo as *mut Apo));
        }
        n
    }
}

// ── IUnknown délégant : toutes nos interfaces APO renvoient vers le contrôleur ──

unsafe fn outer_vtbl(outer: *mut c_void) -> &'static IUnknown_Vtbl {
    unsafe { &**(outer as *const *const IUnknown_Vtbl) }
}

unsafe extern "system" fn del_query<const OFF: usize>(
    this: *mut c_void,
    iid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    unsafe {
        let outer = obj(this, OFF).outer;
        (outer_vtbl(outer).QueryInterface)(outer, iid, ppv)
    }
}

unsafe extern "system" fn del_addref<const OFF: usize>(this: *mut c_void) -> u32 {
    unsafe {
        let outer = obj(this, OFF).outer;
        (outer_vtbl(outer).AddRef)(outer)
    }
}

unsafe extern "system" fn del_release<const OFF: usize>(this: *mut c_void) -> u32 {
    unsafe {
        let outer = obj(this, OFF).outer;
        (outer_vtbl(outer).Release)(outer)
    }
}

const fn delegating<const OFF: usize>() -> IUnknown_Vtbl {
    IUnknown_Vtbl {
        QueryInterface: del_query::<OFF>,
        AddRef: del_addref::<OFF>,
        Release: del_release::<OFF>,
    }
}

static ND_VTBL: IUnknown_Vtbl = IUnknown_Vtbl {
    QueryInterface: nd_query,
    AddRef: nd_addref,
    Release: nd_release,
};

// ── IAudioProcessingObject ──

fn registration_properties(clsid: GUID) -> APO_REG_PROPERTIES {
    fn wide<const N: usize>(s: &str) -> [u16; N] {
        let mut out = [0u16; N];
        for (o, c) in out.iter_mut().zip(s.encode_utf16().take(N - 1)) {
            *o = c;
        }
        out
    }
    APO_REG_PROPERTIES {
        clsid,
        Flags: APO_FLAG(APO_FLAG_DEFAULT.0 | APO_FLAG_INPLACE.0),
        szFriendlyName: wide("Mixeur"),
        szCopyrightInfo: wide("Mixeur"),
        u32MajorVersion: 1,
        u32MinorVersion: 0,
        u32MinInputConnections: 1,
        u32MaxInputConnections: 1,
        u32MinOutputConnections: 1,
        u32MaxOutputConnections: 1,
        u32MaxInstances: u32::MAX,
        u32NumAPOInterfaces: 1,
        iidAPOInterfaceList: [IAudioProcessingObject::IID],
    }
}

/// On n'accepte que le format interne du moteur audio : des f32 entrelacés.
fn float_format(t: &IAudioMediaType) -> Option<UNCOMPRESSEDAUDIOFORMAT> {
    let mut f = UNCOMPRESSEDAUDIOFORMAT::default();
    unsafe { t.GetUncompressedAudioFormat(&mut f).ok()? };
    (f.guidFormatType == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT && f.dwBytesPerSampleContainer == 4)
        .then_some(f)
}

fn format_supported(
    opposite: *mut c_void,
    requested: *mut c_void,
    ppsupported: *mut *mut c_void,
) -> HRESULT {
    guard(|| unsafe {
        if ppsupported.is_null() {
            return E_POINTER;
        }
        *ppsupported = null_mut();
        let Some(req) = IAudioMediaType::from_raw_borrowed(&requested) else {
            return E_POINTER;
        };
        let wanted = float_format(req);
        // APO "en place" : l'entrée et la sortie doivent avoir exactement le même format.
        // Sinon on ne dit pas juste "non" : on propose celui d'en face (S_FALSE). C'est cette
        // proposition que Windows transmet aux applis qui demandent "44,1 kHz, c'est possible ?".
        // Sans elle, Spotify croit la sortie prise en mode exclusif et refuse de jouer.
        if let Some(opp) = IAudioMediaType::from_raw_borrowed(&opposite)
            && let Some(of) = float_format(opp)
        {
            let same = wanted.is_some_and(|rf| {
                of.dwSamplesPerFrame == rf.dwSamplesPerFrame
                    && of.fFramesPerSecond == rf.fFramesPerSecond
            });
            *ppsupported = if same { req } else { opp }.clone().into_raw();
            return if same { S_OK } else { S_FALSE };
        }
        if wanted.is_none() {
            log("format refusé : pas du f32");
            return APOERR_FORMAT_NOT_SUPPORTED;
        }
        *ppsupported = req.clone().into_raw();
        S_OK
    })
}

unsafe extern "system" fn apo_reset(_this: *mut c_void) -> HRESULT {
    S_OK
}

unsafe extern "system" fn apo_get_latency(_this: *mut c_void, p: *mut i64) -> HRESULT {
    if p.is_null() {
        return E_POINTER;
    }
    unsafe { *p = 0 };
    S_OK
}

unsafe extern "system" fn apo_get_registration(
    this: *mut c_void,
    pp: *mut *mut APO_REG_PROPERTIES,
) -> HRESULT {
    guard(|| unsafe {
        if pp.is_null() {
            return E_POINTER;
        }
        let p = CoTaskMemAlloc(size_of::<APO_REG_PROPERTIES>()) as *mut APO_REG_PROPERTIES;
        if p.is_null() {
            return E_OUTOFMEMORY;
        }
        p.write(registration_properties(obj(this, OFF_APO).role.clsid()));
        *pp = p;
        S_OK
    })
}

/// Le mode de traitement demandé (par défaut, voix, communications, brut…), pour le journal.
/// Utile côté micro : une appli en mode "brut" peut demander à se passer des effets.
unsafe fn processing_mode(cb: u32, data: *const u8) -> Option<String> {
    unsafe {
        if data.is_null() || (cb as usize) < size_of::<APOInitSystemEffects2>() {
            return None;
        }
        let init = &*(data as *const APOInitSystemEffects2);
        let m = init.AudioProcessingMode;
        let name = match m.to_u128() {
            0xC18E2F7E_933D_4965_B7D1_1EEF228D2AF3 => "par défaut",
            0x9E90EA20_B493_4FD1_A1A8_7E1361A956CF => "brut (raw)",
            0x98951333_B9CD_48B1_A0A3_FF40682D73F7 => "communications",
            0xFC1CFC9B_B9D6_4CFA_B5E0_4BB2166878B2 => "voix",
            0x4780004E_7133_41D8_8C74_660DADD2C0EE => "média",
            0xB26FEB0D_EC94_477C_9494_D1AB8E753F6E => "film",
            0 => "aucun",
            _ => "autre",
        };
        let discovery = if init.InitializeForDiscoveryOnly.as_bool() {
            ", découverte seulement"
        } else {
            ""
        };
        Some(format!("{name}{discovery}"))
    }
}

/// Le GUID du périphérique sur lequel Windows nous a branchés, ex. "{ac9311d9-…}".
unsafe fn endpoint_guid(cb: u32, data: *const u8) -> Option<String> {
    unsafe {
        if data.is_null() || (cb as usize) < size_of::<APOInitSystemEffects>() {
            return None;
        }
        let init = &*(data as *const APOInitSystemEffects);
        let store = init.pAPOEndpointProperties.as_ref()?;
        let value = store.GetValue(&PKEY_AudioEndpoint_GUID).ok()?;
        let text = PropVariantToStringAlloc(&value).ok()?;
        let guid = text.to_string().ok();
        windows::Win32::System::Com::CoTaskMemFree(Some(text.0 as _));
        guid.map(|g| g.to_ascii_lowercase())
    }
}

unsafe extern "system" fn apo_initialize(this: *mut c_void, cb: u32, data: *const u8) -> HRESULT {
    if cb != 0 && data.is_null() {
        return E_POINTER;
    }
    guard(|| unsafe {
        let s = obj(this, OFF_APO);
        if let Some(mode) = processing_mode(cb, data) {
            log(&format!("Initialize : mode de traitement {mode}"));
        }
        let Some(guid) = endpoint_guid(cb, data) else {
            log(&format!(
                "Initialize ({cb} octets) : périphérique inconnu, réglages neutres"
            ));
            return S_OK;
        };
        let done = match &s.role {
            Role::Endpoint { params, .. } => {
                shm::open_or_create::<SharedBlock>(&shared::mapping_name(&guid)).map(|(m, existed)| {
                    let block = &*m.block::<SharedBlock>();
                    // Premier APO du moteur audio pour ce périphérique : on charge les réglages
                    // sauvegardés.
                    if !existed || !block.is_valid() {
                        block.init(&shm::load_settings(&guid));
                    }
                    params.store(m.block::<SharedBlock>() as *mut _, Ordering::Release);
                    *s.mapping.get() = Some(m);
                    existed
                })
            }
            Role::Stream { block, .. } => {
                shm::open_or_create::<StreamsBlock>(&streams::mapping_name(&guid)).map(|(m, existed)| {
                    let b = &*m.block::<StreamsBlock>();
                    // Sans Mixeur, les flux passent tels quels (l'EQ de la sortie fait tout).
                    if !existed || !b.is_valid() {
                        b.init();
                    }
                    block.store(m.block::<StreamsBlock>() as *mut _, Ordering::Release);
                    *s.mapping.get() = Some(m);
                    existed
                })
            }
        };
        let kind = match s.role {
            Role::Endpoint { .. } => "sortie",
            Role::Stream { .. } => "flux",
        };
        log(&match done {
            Some(true) => format!("Initialize {guid} ({kind}) : zone partagée rejointe"),
            Some(false) => format!("Initialize {guid} ({kind}) : zone partagée créée"),
            None => format!("Initialize {guid} ({kind}) : zone partagée impossible, réglages neutres"),
        });
        S_OK
    })
}

unsafe extern "system" fn apo_is_input(
    _this: *mut c_void,
    opp: *mut c_void,
    req: *mut c_void,
    pp: *mut *mut c_void,
) -> HRESULT {
    format_supported(opp, req, pp)
}

unsafe extern "system" fn apo_is_output(
    _this: *mut c_void,
    opp: *mut c_void,
    req: *mut c_void,
    pp: *mut *mut c_void,
) -> HRESULT {
    format_supported(opp, req, pp)
}

unsafe extern "system" fn apo_channels(this: *mut c_void, p: *mut u32) -> HRESULT {
    if p.is_null() {
        return E_POINTER;
    }
    unsafe { *p = obj(this, OFF_APO).channels.load(Ordering::Relaxed) };
    S_OK
}

static APO_VTBL: IAudioProcessingObject_Vtbl = IAudioProcessingObject_Vtbl {
    base__: delegating::<OFF_APO>(),
    Reset: apo_reset,
    GetLatency: apo_get_latency,
    GetRegistrationProperties: apo_get_registration,
    Initialize: apo_initialize,
    IsInputFormatSupported: apo_is_input,
    IsOutputFormatSupported: apo_is_output,
    GetInputChannelCount: apo_channels,
};

// ── IAudioProcessingObjectConfiguration ──

unsafe extern "system" fn cfg_lock(
    this: *mut c_void,
    nin: u32,
    ppin: *const *const APO_CONNECTION_DESCRIPTOR,
    nout: u32,
    ppout: *const *const APO_CONNECTION_DESCRIPTOR,
) -> HRESULT {
    guard(|| unsafe {
        if nin != 1 || nout != 1 || ppin.is_null() || ppout.is_null() || (*ppin).is_null() {
            return APOERR_NUM_CONNECTIONS_INVALID;
        }
        let Some(fmt) = (**ppin).pFormat.as_ref() else {
            return APOERR_INVALID_CONNECTION_FORMAT;
        };
        let Some(f) = float_format(fmt) else {
            return APOERR_FORMAT_NOT_SUPPORTED;
        };
        let s = obj(this, OFF_CFG);
        s.channels.store(f.dwSamplesPerFrame, Ordering::Relaxed);
        s.sample_rate
            .store(f.fFramesPerSecond as u32, Ordering::Relaxed);
        // Hors traitement : on (re)crée les filtres à la bonne fréquence.
        let mut slot_id = String::new();
        match &s.role {
            Role::Endpoint {
                params, processor, ..
            } => {
                *processor.get() = Processor::new(f.fFramesPerSecond);
                let params = &*params.load(Ordering::Acquire);
                params
                    .sample_rate
                    .store(f.fFramesPerSecond as u32, Ordering::Relaxed);
                params
                    .channels
                    .store(f.dwSamplesPerFrame, Ordering::Relaxed);
            }
            Role::Stream {
                block,
                slot,
                processor,
            } => {
                *processor.get() = StreamProcessor::new(f.fFramesPerSecond);
                s.role.release_slot();
                if let Some(b) = block.load(Ordering::Acquire).as_ref()
                    && let Some(free) = b.claim(std::process::id())
                {
                    slot_id = format!(", flux n° {}", free.id.load(Ordering::Relaxed));
                    slot.store(free as *const Slot as *mut Slot, Ordering::Release);
                }
            }
        }
        log(&format!(
            "LockForProcess : {} Hz, {} canaux{slot_id}",
            f.fFramesPerSecond, f.dwSamplesPerFrame
        ));
        S_OK
    })
}

unsafe extern "system" fn cfg_unlock(this: *mut c_void) -> HRESULT {
    guard(|| unsafe {
        obj(this, OFF_CFG).role.release_slot();
        S_OK
    })
}

static CFG_VTBL: IAudioProcessingObjectConfiguration_Vtbl =
    IAudioProcessingObjectConfiguration_Vtbl {
        base__: delegating::<OFF_CFG>(),
        LockForProcess: cfg_lock,
        UnlockForProcess: cfg_unlock,
    };

// ── IAudioProcessingObjectRT : le traitement temps réel ──

unsafe extern "system" fn rt_process(
    this: *mut c_void,
    nin: u32,
    ppin: *const *const APO_CONNECTION_PROPERTY,
    nout: u32,
    ppout: *mut *mut APO_CONNECTION_PROPERTY,
) {
    // Temps réel : aucune allocation, aucun verrou, aucun accès fichier ici.
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
        if nin < 1
            || nout < 1
            || ppin.is_null()
            || ppout.is_null()
            || (*ppin).is_null()
            || (*ppout).is_null()
        {
            return;
        }
        let input = &**ppin;
        let output = &mut **ppout;
        let frames = input.u32ValidFrameCount;
        output.u32ValidFrameCount = frames;
        output.u32BufferFlags = input.u32BufferFlags;
        if output.pBuffer == 0 {
            return;
        }
        let s = obj(this, OFF_RT);
        let channels = s.channels.load(Ordering::Relaxed) as usize;
        if channels == 0 {
            return;
        }
        let mut src = input.pBuffer as *const f32;
        let silent = input.u32BufferFlags == BUFFER_SILENT || src.is_null();
        if silent {
            // Bloc "silencieux" : son contenu n'est pas fiable. On le remplace par de vrais zéros
            // et on le traite quand même : la soundboard et les traînes d'écho/réverb doivent passer.
            std::ptr::write_bytes(output.pBuffer as *mut f32, 0, frames as usize * channels);
            src = output.pBuffer as *const f32;
            output.u32BufferFlags = BUFFER_VALID;
        }
        let dst = output.pBuffer as *mut f32;
        match &s.role {
            Role::Endpoint {
                params, processor, ..
            } => {
                // Réglages vivants : la zone partagée avec Mixeur (ou les réglages de secours).
                let params = &*params.load(Ordering::Acquire);
                (*processor.get()).process(params, src, dst, frames as usize, channels);
            }
            Role::Stream {
                block,
                slot,
                processor,
            } => {
                let n = frames as usize * channels;
                if src != dst as *const f32 {
                    std::ptr::copy_nonoverlapping(src, dst, n);
                }
                let (Some(block), Some(slot)) = (
                    block.load(Ordering::Acquire).as_ref(),
                    slot.load(Ordering::Acquire).as_ref(),
                ) else {
                    return; // pas de case : le son passe tel quel
                };
                if channels <= MAX_CHANNELS {
                    let buf = std::slice::from_raw_parts_mut(dst, n);
                    if !(*processor.get()).process(block, slot, buf, channels, silent) {
                        output.u32BufferFlags = BUFFER_SILENT;
                    }
                }
            }
        }
    }));
}

unsafe extern "system" fn rt_calc_in(_this: *mut c_void, frames: u32) -> u32 {
    frames
}

unsafe extern "system" fn rt_calc_out(_this: *mut c_void, frames: u32) -> u32 {
    frames
}

static RT_VTBL: IAudioProcessingObjectRT_Vtbl = IAudioProcessingObjectRT_Vtbl {
    base__: delegating::<OFF_RT>(),
    APOProcess: rt_process,
    CalcInputFrames: rt_calc_in,
    CalcOutputFrames: rt_calc_out,
};

// ── IAudioSystemEffects2 (inclut IAudioSystemEffects) ──

unsafe extern "system" fn fx_get_effects_list(
    _this: *mut c_void,
    ppids: *mut *mut GUID,
    pcount: *mut u32,
    _event: HANDLE,
) -> HRESULT {
    if ppids.is_null() || pcount.is_null() {
        return E_POINTER;
    }
    // On ne déclare aucun effet "nommé" (amélioration des basses, etc.) à Windows.
    unsafe {
        *ppids = null_mut();
        *pcount = 0;
    }
    S_OK
}

static FX_VTBL: IAudioSystemEffects2_Vtbl = IAudioSystemEffects2_Vtbl {
    base__: IAudioSystemEffects_Vtbl {
        base__: delegating::<OFF_FX>(),
    },
    GetEffectsList: fx_get_effects_list,
};

// ═══════════════════════════ fabrique COM + exports ═══════════════════════════

#[implement(IClassFactory)]
struct Factory {
    stream: bool,
}

impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(
        &self,
        outer: Ref<IUnknown>,
        riid: *const GUID,
        ppv: *mut *mut c_void,
    ) -> Result<()> {
        if ppv.is_null() || riid.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe {
            *ppv = null_mut();
            let outer_raw = outer.ok().map(|u| u.as_raw()).unwrap_or(null_mut());
            let iid = *riid;
            log(&format!(
                "CreateInstance : agrégé={} interface={iid:?}",
                !outer_raw.is_null()
            ));
            // Règle COM : un objet agrégé ne peut être demandé que par son IUnknown.
            if !outer_raw.is_null() && iid != IUnknown::IID {
                return Err(CLASS_E_NOAGGREGATION.into());
            }
            let nd = Apo::create(outer_raw, self.stream);
            let hr = nd_query(nd, riid, ppv);
            nd_release(nd); // la référence de création ; il reste celle rendue à l'appelant
            hr.ok()
        }
    }

    fn LockServer(&self, _lock: BOOL) -> Result<()> {
        Ok(())
    }
}

/// Appelée par COM pour obtenir la fabrique de notre classe.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllGetClassObject(
    rclsid: *const GUID,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if rclsid.is_null() || riid.is_null() || ppv.is_null() {
        return E_POINTER;
    }
    unsafe {
        *ppv = null_mut();
        let stream = match *rclsid {
            CLSID_MIXEUR_APO => false,
            CLSID_MIXEUR_STREAM_APO => true,
            _ => return CLASS_E_CLASSNOTAVAILABLE,
        };
        static FIRST: AtomicBool = AtomicBool::new(true);
        if FIRST.swap(false, Ordering::Relaxed) {
            log("DLL chargée par Windows (DllGetClassObject)");
        }
        let factory: IClassFactory = Factory { stream }.into();
        factory.query(riid, ppv)
    }
}

/// Windows demande s'il peut décharger la DLL.
#[unsafe(no_mangle)]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    if LIVE_OBJECTS.load(Ordering::SeqCst) == 0 {
        S_OK
    } else {
        S_FALSE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn factory() -> IClassFactory {
        factory_of(CLSID_MIXEUR_APO)
    }

    fn factory_of(clsid: GUID) -> IClassFactory {
        unsafe {
            let mut f: *mut c_void = null_mut();
            assert_eq!(
                DllGetClassObject(&clsid, &IClassFactory::IID, &mut f),
                S_OK
            );
            IClassFactory::from_raw(f)
        }
    }

    /// Création normale (sans agrégation) : toutes les interfaces répondent.
    #[test]
    fn factory_creates_an_apo() {
        unsafe {
            let apo: IAudioProcessingObject = factory().CreateInstance(None).unwrap();
            assert_eq!(apo.GetLatency().unwrap(), 0);
            let props = apo.GetRegistrationProperties().unwrap();
            assert_eq!((*props).clsid, CLSID_MIXEUR_APO);
            windows::Win32::System::Com::CoTaskMemFree(Some(props as _));
            let _rt: IAudioProcessingObjectRT = apo.cast().unwrap();
            let _cfg: IAudioProcessingObjectConfiguration = apo.cast().unwrap();
            let _fx: IAudioSystemEffects = apo.cast().unwrap();
            let fx2: IAudioSystemEffects2 = apo.cast().unwrap();
            let mut ids: *mut GUID = null_mut();
            let mut n = 99u32;
            fx2.GetEffectsList(&mut ids, &mut n, HANDLE::default())
                .unwrap();
            assert_eq!(n, 0);
            // Identité COM : toutes les interfaces ramènent au même IUnknown.
            let u1: IUnknown = apo.cast().unwrap();
            let u2: IUnknown = fx2.cast().unwrap();
            assert_eq!(u1.as_raw(), u2.as_raw());
        }
    }

    /// Un objet "externe" quelconque, pour simuler l'agrégation faite par Windows.
    #[implement(IAudioMediaType)]
    struct FakeFormat {
        rate: f32,
        channels: u32,
    }

    const F48: FakeFormat = FakeFormat {
        rate: 48_000.0,
        channels: 2,
    };

    impl IAudioMediaType_Impl for FakeFormat_Impl {
        fn IsCompressedFormat(&self) -> Result<BOOL> {
            Ok(false.into())
        }
        fn IsEqual(&self, _other: Ref<IAudioMediaType>) -> Result<u32> {
            Ok(0xF)
        }
        fn GetAudioFormat(&self) -> *mut windows::Win32::Media::Audio::WAVEFORMATEX {
            null_mut()
        }
        fn GetUncompressedAudioFormat(&self, f: *mut UNCOMPRESSEDAUDIOFORMAT) -> Result<()> {
            unsafe {
                *f = UNCOMPRESSEDAUDIOFORMAT {
                    guidFormatType: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
                    dwSamplesPerFrame: self.channels,
                    dwBytesPerSampleContainer: 4,
                    dwValidBitsPerSample: 32,
                    fFramesPerSecond: self.rate,
                    dwChannelMask: 3,
                }
            };
            Ok(())
        }
    }

    /// Création agrégée, comme le fait le moteur audio de Windows.
    #[test]
    fn supports_aggregation() {
        unsafe {
            let outer: IUnknown = F48.into();
            // Agrégé : on ne peut demander que IUnknown…
            assert!(
                factory()
                    .CreateInstance::<_, IAudioProcessingObject>(&outer)
                    .is_err()
            );
            // … et on reçoit l'IUnknown non délégant de l'objet interne.
            let inner: IUnknown = factory().CreateInstance(&outer).unwrap();
            let apo: IAudioProcessingObject = inner.cast().unwrap();
            assert_eq!(apo.GetLatency().unwrap(), 0);
            // L'IUnknown d'une interface agrégée délègue à l'objet externe.
            let via_apo: IAudioMediaType = apo.cast().unwrap();
            let _ = via_apo;
            drop(apo);
            drop(inner); // détruit l'objet interne
        }
    }

    /// Une appli demande du 44,1 kHz (Spotify) ou du mono sur une sortie en 48 kHz stéréo : on
    /// doit répondre "pas exactement, mais voici ce qui marche", jamais un refus sec.
    #[test]
    fn other_formats_get_a_suggestion() {
        for clsid in [CLSID_MIXEUR_APO, CLSID_MIXEUR_STREAM_APO] {
            let apo: IAudioProcessingObject =
                unsafe { factory_of(clsid).CreateInstance(None).unwrap() };
            let vt = unsafe { &**(apo.as_raw() as *const *const IAudioProcessingObject_Vtbl) };
            let out: IAudioMediaType = F48.into();
            for (rate, channels, expected) in
                [(48_000.0, 2, S_OK), (44_100.0, 2, S_FALSE), (48_000.0, 1, S_FALSE)]
            {
                let ask: IAudioMediaType = FakeFormat { rate, channels }.into();
                for check in [vt.IsInputFormatSupported, vt.IsOutputFormatSupported] {
                    unsafe {
                        let mut p = null_mut();
                        let hr = check(apo.as_raw(), out.as_raw(), ask.as_raw(), &mut p);
                        assert_eq!(hr, expected, "{rate} Hz, {channels} canaux");
                        let got = float_format(&IAudioMediaType::from_raw(p)).unwrap();
                        assert_eq!((got.fFramesPerSecond, got.dwSamplesPerFrame), (48_000.0, 2));
                    }
                }
            }
        }
    }

    /// Le cycle complet (formats, LockForProcess, traitement), réglages neutres.
    #[test]
    fn full_cycle_is_transparent_by_default() {
        unsafe {
            let apo: IAudioProcessingObject = factory().CreateInstance(None).unwrap();
            apo.Initialize(&[]).unwrap();
            let fmt: IAudioMediaType = F48.into();
            apo.IsInputFormatSupported(&fmt, &fmt).unwrap();
            apo.IsOutputFormatSupported(&fmt, &fmt).unwrap();

            let cfg: IAudioProcessingObjectConfiguration = apo.cast().unwrap();
            let mut buf = vec![1.0f32; 960];
            let desc = APO_CONNECTION_DESCRIPTOR {
                Type: APO_CONNECTION_BUFFER_TYPE_EXTERNAL,
                pBuffer: buf.as_mut_ptr() as usize,
                u32MaxFrameCount: 480,
                pFormat: std::mem::ManuallyDrop::new(Some(fmt.clone())),
                u32Signature: 0,
            };
            let pdesc: *const APO_CONNECTION_DESCRIPTOR = &desc;
            cfg.LockForProcess(&[pdesc], &[pdesc]).unwrap();
            assert_eq!(apo.GetInputChannelCount().unwrap(), 2);

            let rt: IAudioProcessingObjectRT = apo.cast().unwrap();
            let mut conn = APO_CONNECTION_PROPERTY {
                pBuffer: buf.as_mut_ptr() as usize,
                u32ValidFrameCount: 480,
                u32BufferFlags: BUFFER_VALID,
                u32Signature: 0,
            };
            let mut out_ptr: *mut APO_CONNECTION_PROPERTY = &mut conn;
            let in_ptr: *const APO_CONNECTION_PROPERTY = out_ptr;
            rt.APOProcess(1, &in_ptr, 1, &mut out_ptr);
            // EQ à plat et 0 dB par défaut : le son ressort intact.
            assert!(buf.iter().all(|&s| (s - 1.0).abs() < 1e-5));
            cfg.UnlockForProcess().unwrap();
            std::mem::ManuallyDrop::into_inner(desc.pFormat);
        }
    }

    /// Deux applis en même temps, comme dans le moteur audio : chaque objet "flux" prend sa
    /// case, applique sa propre courbe, et la rend à la fin.
    #[test]
    fn stream_apos_are_independent() {
        unsafe {
            let block = StreamsBlock::boxed();
            block.init();
            block.per_app.store(1, Ordering::Relaxed);
            let fmt: IAudioMediaType = F48.into();
            let mut bufs = [vec![0.1f32; 960], vec![0.1f32; 960]];
            let mut apos = Vec::new();
            for buf in &mut bufs {
                let apo: IAudioProcessingObject = factory_of(CLSID_MIXEUR_STREAM_APO)
                    .CreateInstance(None)
                    .unwrap();
                let props = apo.GetRegistrationProperties().unwrap();
                assert_eq!((*props).clsid, CLSID_MIXEUR_STREAM_APO);
                windows::Win32::System::Com::CoTaskMemFree(Some(props as _));
                let Role::Stream { block: b, .. } = &obj(apo.as_raw(), OFF_APO).role else {
                    panic!("mauvais rôle")
                };
                b.store(&*block as *const _ as *mut _, Ordering::Release);
                let desc = APO_CONNECTION_DESCRIPTOR {
                    Type: APO_CONNECTION_BUFFER_TYPE_EXTERNAL,
                    pBuffer: buf.as_mut_ptr() as usize,
                    u32MaxFrameCount: 480,
                    pFormat: std::mem::ManuallyDrop::new(Some(fmt.clone())),
                    u32Signature: 0,
                };
                let p: *const APO_CONNECTION_DESCRIPTOR = &desc;
                let cfg: IAudioProcessingObjectConfiguration = apo.cast().unwrap();
                cfg.LockForProcess(&[p], &[p]).unwrap();
                std::mem::ManuallyDrop::into_inner(desc.pFormat);
                apos.push(apo);
            }
            let me = std::process::id();
            assert!((0..2).all(|i| block.slots[i].owner.load(Ordering::Relaxed) == me));
            // Le premier a sa courbe (-20 dB), le deuxième suit la sortie (neutre).
            let mut quiet = streams::Curve::neutral();
            quiet.gain_db = -20.0;
            block.slots[0].own.store(&quiet);
            block.slots[0].has_own.store(1, Ordering::Release);
            for (apo, buf) in apos.iter().zip(&mut bufs) {
                let rt: IAudioProcessingObjectRT = apo.cast().unwrap();
                let mut conn = APO_CONNECTION_PROPERTY {
                    pBuffer: buf.as_mut_ptr() as usize,
                    u32ValidFrameCount: 480,
                    u32BufferFlags: BUFFER_VALID,
                    u32Signature: 0,
                };
                let mut out: *mut APO_CONNECTION_PROPERTY = &mut conn;
                let inp: *const APO_CONNECTION_PROPERTY = out;
                rt.APOProcess(1, &inp, 1, &mut out);
            }
            assert!((bufs[0][959] - 0.01).abs() < 1e-5);
            assert!((bufs[1][959] - 0.1).abs() < 1e-5);
            let cfg: IAudioProcessingObjectConfiguration = apos[0].cast().unwrap();
            cfg.UnlockForProcess().unwrap();
            drop(cfg);
            assert_eq!(block.slots[0].owner.load(Ordering::Relaxed), 0);
            apos.clear();
            assert_eq!(block.slots[1].owner.load(Ordering::Relaxed), 0);
        }
    }
}
