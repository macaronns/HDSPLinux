use eframe::egui;
use serde::{Deserialize, Serialize};
use std::env;
use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::io::AsRawFd;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::ptr;
use std::thread;
use std::time::{Duration, Instant};
use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

#[link(name = "asound")]
extern "C" {
    fn snd_ctl_open(
        handle: *mut *mut libc::c_void,
        name: *const libc::c_char,
        mode: libc::c_int,
    ) -> libc::c_int;
    fn snd_ctl_close(handle: *mut libc::c_void) -> libc::c_int;
    fn snd_ctl_elem_id_malloc(ptr: *mut *mut libc::c_void) -> libc::c_int;
    fn snd_ctl_elem_id_free(obj: *mut libc::c_void);
    fn snd_ctl_elem_id_set_interface(obj: *mut libc::c_void, val: libc::c_int);
    fn snd_ctl_elem_id_set_name(obj: *mut libc::c_void, val: *const libc::c_char);
    fn snd_ctl_elem_id_set_numid(obj: *mut libc::c_void, val: libc::c_uint);
    fn snd_ctl_elem_value_malloc(ptr: *mut *mut libc::c_void) -> libc::c_int;
    fn snd_ctl_elem_value_free(obj: *mut libc::c_void);
    fn snd_ctl_elem_value_set_id(obj: *mut libc::c_void, ptr: *const libc::c_void);
    fn snd_ctl_elem_value_set_integer(
        obj: *mut libc::c_void,
        idx: libc::c_uint,
        val: libc::c_long,
    );
    fn snd_ctl_elem_value_set_enumerated(
        obj: *mut libc::c_void,
        idx: libc::c_uint,
        val: libc::c_uint,
    );
    fn snd_ctl_elem_write(ctl: *mut libc::c_void, data: *mut libc::c_void) -> libc::c_int;
}

const SND_CTL_ELEM_IFACE_HWDEP: libc::c_int = 1;
const SND_CTL_ELEM_IFACE_MIXER: libc::c_int = 2;
const SND_CTL_ELEM_IFACE_PCM: libc::c_int = 3;

#[repr(C)]
struct HdspPeakRms {
    input_peaks: [u32; 26],
    playback_peaks: [u32; 26],
    output_peaks: [u32; 26],
    input_rms: [u64; 26],
    playback_rms: [u64; 26],
    output_rms: [u64; 26],
    speed: u8,
    _pad: [u8; 3],
    status2: i32,
}

impl Default for HdspPeakRms {
    fn default() -> Self {
        Self {
            input_peaks: [0; 26],
            playback_peaks: [0; 26],
            output_peaks: [0; 26],
            input_rms: [0; 26],
            playback_rms: [0; 26],
            output_rms: [0; 26],
            speed: 0,
            _pad: [0; 3],
            status2: 0,
        }
    }
}

const SNDRV_HDSP_IOCTL_GET_PEAK_RMS: libc::c_ulong = 0x83B0_4840;

const IN_ADA8000_FIRST: usize = 8; // Entrées ADAT 2 = 8..15 (In 9..16)
const PB_1_L: usize = 26;          // AUX0
const PB_2_R: usize = 27;          // AUX1
const PB_3_MON_L: usize = 28;      // AUX2 : Canal matériel dédié au retour monitoring vocal
const PB_4_MON_R: usize = 29;      // AUX3 : Canal matériel dédié au retour monitoring vocal
const PB_9_FL: usize = 34;         // AUX8
const PB_10_FR: usize = 35;        // AUX9
const PB_11_FC: usize = 36;        // AUX10
const PB_12_LFE: usize = 37;       // AUX11
const PB_13_RL: usize = 38;        // AUX12
const PB_14_RR: usize = 39;        // AUX13
const PB_15_SL: usize = 40;        // AUX14
const PB_16_SR: usize = 41;        // AUX15

const OUT_ADAT9_AVG: usize = 8;
const OUT_ADAT10_AVD: usize = 9;
const OUT_ADAT13_ARG: usize = 12;
const OUT_ADAT14_ARD: usize = 13;

const AUTOCAL_FREQS: [f32; 8] = [
    63.0, 125.0, 250.0, 500.0, 1000.0, 2500.0, 6300.0, 12500.0,
];

const DBX_RTAM_CAPSULE_OFFSET_DB: [f32; 8] = [-0.5, 0.0, 0.0, 0.0, 0.0, 0.4, 1.4, 1.8];

#[derive(PartialEq, Clone, Copy, Debug, Serialize, Deserialize)]
enum ActiveTab {
    MixerAndRouting,
    Dbx286sProcessor,
    SpeakerCalibrationEq,
}

#[derive(PartialEq, Clone, Copy, Debug, Serialize, Deserialize)]
enum RoutingMode {
    Mono1Xlr,
    Stereo,
    MirrorQuad,
    GamingSpatial,
    Surround71,
    Cinema71Dcp,
}

fn default_gaming_ambient_db() -> f32 {
    -6.0_f32
}

fn default_gaming_rear_boost_db() -> f32 {
    4.0_f32 // +4 dB par défaut pour que l'arrière soit bien fort !
}

fn default_gaming_rear_bias() -> f32 {
    0.25_f32 // Favorise légèrement l'envoi des sons directionnels vers l'arrière sur Sober
}

#[derive(PartialEq, Clone, Copy, Debug, Serialize, Deserialize)]
enum DbxStereoMode {
    MonoDualCentered,
    MonoSingleCh,
    StereoTwoXlr,
}

impl Default for DbxStereoMode {
    fn default() -> Self {
        DbxStereoMode::MonoDualCentered
    }
}

// Choix du vrai moteur DSP pour l'onglet 2 (FabFilter/Carla, LADSPA C swh-plugins, ou Builtin)
#[derive(PartialEq, Clone, Copy, Debug, Serialize, Deserialize)]
enum VocalDspBackend {
    CarlaFabFilterRack,
    LadspaRealPlugins,
    BuiltinBiquadsOnly,
}

impl Default for VocalDspBackend {
    fn default() -> Self {
        VocalDspBackend::LadspaRealPlugins
    }
}

#[derive(PartialEq, Clone, Copy, Debug, Serialize, Deserialize)]
enum RtaMicInputSource {
    Ada8000Xlr(usize),
    Ur22Input1,
    Ur22Input2,
    Adat1Xlr(usize),
}

impl Default for RtaMicInputSource {
    fn default() -> Self {
        RtaMicInputSource::Ada8000Xlr(0)
    }
}

impl RtaMicInputSource {
    fn label(self) -> String {
        match self {
            RtaMicInputSource::Ada8000Xlr(ch) => {
                format!(
                    "Behringer ADA8000 — Prise XLR {} (ADAT In {} / AUX{})",
                    ch + 1,
                    ch + 9,
                    ch + 8
                )
            }
            RtaMicInputSource::Ur22Input1 => {
                "Steinberg UR22mkII — Input 1 (Prise XLR Gauche +48V)".to_string()
            }
            RtaMicInputSource::Ur22Input2 => {
                "Steinberg UR22mkII — Input 2 (Prise XLR Droite +48V)".to_string()
            }
            RtaMicInputSource::Adat1Xlr(ch) => {
                format!("RME ADAT 1 — Canal {} (In {} / AUX{})", ch + 1, ch + 1, ch)
            }
        }
    }
}

#[derive(PartialEq, Clone, Copy, Debug, Serialize, Deserialize)]
enum AdaInputMonitorTarget {
    Muted,
    ToFront9_10,
    ToRear13_14,
    ToQuadFrontRear,
    Direct1To1Adat2,
}

#[derive(PartialEq, Clone, Copy, Debug, Serialize, Deserialize)]
enum ClockRate {
    Hz44100,
    Hz48000,
}

impl ClockRate {
    fn as_hz(self) -> u32 {
        match self {
            ClockRate::Hz44100 => 44100,
            ClockRate::Hz48000 => 48000,
        }
    }
}

#[derive(PartialEq, Clone, Copy, Debug)]
enum AdatState {
    Sync,
    Lock,
    NoLock,
    Unknown,
}

#[derive(PartialEq, Clone, Copy, Debug)]
enum CalibrationTarget {
    AllActiveSpeakers,
    FrontLeftAdat9,
    FrontRightAdat10,
    RearLeftAdat13,
    RearRightAdat14,
}

#[derive(PartialEq, Clone, Copy, Debug)]
enum FullWindowMode {
    SubmixConsole3Rows,
    MatrixGrid52x26,
}

#[derive(PartialEq, Clone, Copy, Debug)]
enum ChannelBankFilter {
    Adat2Ada8000,
    Adat1,
    Adat3,
    Spdif,
    All26,
}

impl ChannelBankFilter {
    fn range(self) -> std::ops::Range<usize> {
        match self {
            ChannelBankFilter::Adat2Ada8000 => 8..16,
            ChannelBankFilter::Adat1 => 0..8,
            ChannelBankFilter::Adat3 => 16..24,
            ChannelBankFilter::Spdif => 24..26,
            ChannelBankFilter::All26 => 0..26,
        }
    }
}

fn default_ui_scale() -> f32 {
    1.10_f32
}

fn default_true() -> bool {
    true
}

fn default_monitor_gain_db() -> f32 {
    -25.0_f32
}

fn default_ada8000_xlr_mask() -> [bool; 8] {
    [true, true, false, false, false, false, false, false]
}

fn default_adat1_xlr_mask() -> [bool; 8] {
    [false; 8]
}

fn default_carla_node_prefix() -> String {
    "Carla".to_string()
}

#[derive(Serialize, Deserialize, Clone)]
struct Dbx286sConfig {
    enabled: bool,
    #[serde(default)]
    backend: VocalDspBackend,
    #[serde(default = "default_carla_node_prefix")]
    carla_node_prefix: String,
    #[serde(default)]
    stereo_mode: DbxStereoMode,
    #[serde(default = "default_ada8000_xlr_mask")]
    ada8000_xlr_enabled: [bool; 8],
    #[serde(default = "default_adat1_xlr_mask")]
    adat1_xlr_enabled: [bool; 8],
    #[serde(default = "default_true")]
    ur22_xlr1_enabled: bool,
    #[serde(default)]
    ur22_xlr2_enabled: bool,
    #[serde(default)]
    monitor_to_rme_speakers: bool,
    #[serde(default = "default_monitor_gain_db")]
    monitor_gain_db: f32, // Atténuation matérielle dédiée au retour voix (-25 dB par défaut)
    target_source: String,
    preamp_gain_db: f32,
    highpass_80hz: bool,
    #[serde(default = "default_true")]
    deep_bass_65hz: bool,
    comp_drive: f32,
    comp_density: f32,
    deesser_freq_hz: f32,
    deesser_amount: f32,
    enhancer_lf_detail: f32,
    enhancer_hf_detail: f32,
    gate_threshold_db: f32,
    gate_ratio: f32,
}

impl Default for Dbx286sConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            backend: VocalDspBackend::LadspaRealPlugins,
            carla_node_prefix: "Carla".to_string(),
            stereo_mode: DbxStereoMode::MonoDualCentered,
            ada8000_xlr_enabled: default_ada8000_xlr_mask(),
            adat1_xlr_enabled: default_adat1_xlr_mask(),
            ur22_xlr1_enabled: true,
            ur22_xlr2_enabled: false,
            monitor_to_rme_speakers: false,
            monitor_gain_db: -25.0,
            target_source: String::new(),
            preamp_gain_db: 0.0,
            highpass_80hz: false,
            deep_bass_65hz: true,
            comp_drive: 5.5,
            comp_density: 6.0,
            deesser_freq_hz: 5600.0,
            deesser_amount: 6.5,
            enhancer_lf_detail: 6.5,
            enhancer_hf_detail: 2.0,
            gate_threshold_db: -48.0,
            gate_ratio: 2.0,
        }
    }
}

#[derive(Serialize, Deserialize, Clone)]
struct EqBand {
    enabled: bool,
    freq_hz: f32,
    gain_db: f32,
    q: f32,
}

#[derive(Serialize, Deserialize, Clone)]
struct SpeakerEqProfile {
    name: String,
    delay_ms: f32,
    invert_phase: bool,
    bands: Vec<EqBand>,
}

impl SpeakerEqProfile {
    fn default_8_bands() -> Vec<EqBand> {
        vec![
            EqBand { enabled: true, freq_hz: 63.0, gain_db: 0.0, q: 1.1 },
            EqBand { enabled: true, freq_hz: 125.0, gain_db: 0.0, q: 1.2 },
            EqBand { enabled: true, freq_hz: 250.0, gain_db: 0.0, q: 1.4 },
            EqBand { enabled: true, freq_hz: 500.0, gain_db: 0.0, q: 1.4 },
            EqBand { enabled: true, freq_hz: 1000.0, gain_db: 0.0, q: 1.4 },
            EqBand { enabled: true, freq_hz: 2500.0, gain_db: 0.0, q: 1.4 },
            EqBand { enabled: true, freq_hz: 6300.0, gain_db: 0.0, q: 1.4 },
            EqBand { enabled: true, freq_hz: 12500.0, gain_db: 0.0, q: 1.0 },
        ]
    }

    fn new(name: &str) -> Self {
        Self {
            name: name.to_string(),
            delay_ms: 0.0,
            invert_phase: false,
            bands: Self::default_8_bands(),
        }
    }

    fn ensure_8_bands(&mut self) {
        if self.bands.len() < 8 {
            let defaults = Self::default_8_bands();
            for i in self.bands.len()..8 {
                self.bands.push(defaults[i].clone());
            }
        } else if self.bands.len() > 8 {
            self.bands.truncate(8);
        }
    }

    fn reset_flat(&mut self) {
        self.delay_ms = 0.0;
        self.invert_phase = false;
        self.bands = Self::default_8_bands();
    }
}

#[derive(Serialize, Deserialize, Clone)]
struct SavedConfig {
    #[serde(default = "default_ui_scale")]
    ui_scale: f32,
    mode: RoutingMode,
    clock_rate: ClockRate,
    dcp_mute_ch78_hi_vin: bool,
    safe_limit_locked: bool,
    master_db: f32,
    front_trim_db: f32,
    rear_trim_db: f32,
    center_mix_db: f32,
    lfe_mix_db: f32,
    lfe_to_rear: bool,
    side_mix_db: f32,
    #[serde(default = "default_gaming_ambient_db")]
    gaming_ambient_db: f32,
    #[serde(default = "default_gaming_rear_boost_db")]
    gaming_rear_boost_db: f32,
    #[serde(default = "default_gaming_rear_bias")]
    gaming_rear_bias: f32,
    ada_input_target: AdaInputMonitorTarget,
    ada_input_gain_db: f32,
    dbx: Dbx286sConfig,
    #[serde(default)]
    rta_mic_source: RtaMicInputSource,
    #[serde(default = "default_true")]
    rta_mic_compensation: bool,
    eq_enabled: bool,
    speakers: [SpeakerEqProfile; 4],
}

impl Default for SavedConfig {
    fn default() -> Self {
        Self {
            ui_scale: 1.10_f32,
            mode: RoutingMode::MirrorQuad,
            clock_rate: ClockRate::Hz44100,
            dcp_mute_ch78_hi_vin: false,
            safe_limit_locked: true,
            master_db: -20.0,
            front_trim_db: 0.0,
            rear_trim_db: -2.4,
            center_mix_db: -3.0,
            lfe_mix_db: -6.0,
            lfe_to_rear: false,
            side_mix_db: -1.5,
            gaming_ambient_db: -6.0,
            gaming_rear_boost_db: 4.0,
            gaming_rear_bias: 0.25,
            ada_input_target: AdaInputMonitorTarget::Muted,
            ada_input_gain_db: 0.0,
            dbx: Dbx286sConfig::default(),
            rta_mic_source: RtaMicInputSource::Ada8000Xlr(0),
            rta_mic_compensation: true,
            eq_enabled: false,
            speakers: [
                SpeakerEqProfile::new("Avant Gauche (ADAT 9)"),
                SpeakerEqProfile::new("Avant Droite (ADAT 10)"),
                SpeakerEqProfile::new("Arrière Gauche (ADAT 13)"),
                SpeakerEqProfile::new("Arrière Droite (ADAT 14)"),
            ],
        }
    }
}

#[derive(Serialize, Deserialize, Clone)]
struct NamedPreset {
    name: String,
    config: SavedConfig,
}

struct AutoCalEngine {
    running: bool,
    speakers_queue: Vec<usize>,
    current_q_idx: usize,
    current_burst: usize,
    total_bursts: usize,
    step_deadline: Option<Instant>,
    play_child: Option<Child>,
    rec_child: Option<Child>,
    accum_delay_ms: [Vec<f32>; 4],
    accum_polarity: [i32; 4],
    accum_rms_db: [Vec<f32>; 4],
    accum_bands_db: [[Vec<f32>; 8]; 4],
    log_report: Vec<String>,
}

impl Default for AutoCalEngine {
    fn default() -> Self {
        Self {
            running: false,
            speakers_queue: Vec::new(),
            current_q_idx: 0,
            current_burst: 0,
            total_bursts: 3,
            step_deadline: None,
            play_child: None,
            rec_child: None,
            accum_delay_ms: Default::default(),
            accum_polarity: [0; 4],
            accum_rms_db: Default::default(),
            accum_bands_db: Default::default(),
            log_report: Vec::new(),
        }
    }
}

struct GamingDspShared {
    stop: AtomicBool,
    ambient_db_bits: AtomicU32,
    rear_boost_db_bits: AtomicU32,
    rear_bias_bits: AtomicU32, // -1.0 (Avant) .. +1.0 (Arrière)
}

impl GamingDspShared {
    fn new(ambient_db: f32, rear_boost_db: f32, rear_bias: f32) -> Self {
        Self {
            stop: AtomicBool::new(false),
            ambient_db_bits: AtomicU32::new(ambient_db.to_bits()),
            rear_boost_db_bits: AtomicU32::new(rear_boost_db.to_bits()),
            rear_bias_bits: AtomicU32::new(rear_bias.to_bits()),
        }
    }

    fn update(&self, ambient_db: f32, rear_boost_db: f32, rear_bias: f32) {
        self.ambient_db_bits.store(ambient_db.to_bits(), Ordering::Relaxed);
        self.rear_boost_db_bits.store(rear_boost_db.to_bits(), Ordering::Relaxed);
        self.rear_bias_bits.store(rear_bias.to_bits(), Ordering::Relaxed);
    }

    fn load(&self) -> (f32, f32, f32) {
        (
            f32::from_bits(self.ambient_db_bits.load(Ordering::Relaxed)),
            f32::from_bits(self.rear_boost_db_bits.load(Ordering::Relaxed)),
            f32::from_bits(self.rear_bias_bits.load(Ordering::Relaxed)),
        )
    }
}

struct RmeTotalMixApp {
    active_tab: ActiveTab,
    selected_speaker_idx: usize,
    import_path_input: String,
    panic_muted: bool,
    show_adat1_in_dbx: bool,

    cal_target: CalibrationTarget,
    cal_duration_sec: f32,
    cal_level_db: f32,
    cal_fixed_freq_hz: f32,
    sweep_child: Option<Child>,
    sweep_active_until: Option<Instant>,
    autocal: AutoCalEngine,
    eq_dsp_child: Option<Child>,
    carla_child: Option<Child>,
    gaming_dsp: Option<Arc<GamingDspShared>>,

    show_full_26x26_window: bool,
    full_win_mode: FullWindowMode,
    full_win_bank: ChannelBankFilter,
    selected_submix_output: usize,
    matrix_db: [[f32; 26]; 52],

    presets: Vec<NamedPreset>,
    selected_preset_idx: usize,
    new_preset_name: String,

    card_index: usize,
    ctl_handle: *mut libc::c_void,
    hwdep_file: Option<fs::File>,
    peaks: HdspPeakRms,
    cfg: SavedConfig,

    loopback_child: Option<Child>,
    dbx_child: Option<Child>,

    adat2_state: AdatState,
    hw_freq_hz: u32,
    pw_rme_rate_hz: u32,
    pw_virtual_rate_hz: u32,
    last_status_poll: Instant,
    status_msg: String,
}

impl RmeTotalMixApp {
    fn new(headless_apply_only: bool) -> Self {
        println!(
            "[DEBUG] Démarrage de RmeTotalMixApp (headless={})",
            headless_apply_only
        );
        let card_index = Self::detect_rme_card().unwrap_or(0);
        println!(
            "[DEBUG] Carte RME HDSP 9652 détectée sur /proc/asound/card{}/hdsp",
            card_index
        );

        let ctl_handle = Self::open_alsa_ctl(card_index);
        let hwdep_path = format!("/dev/snd/hwC{}D0", card_index);
        let hwdep_file = OpenOptions::new().read(true).open(&hwdep_path).ok();
        println!(
            "[DEBUG] Interface matérielle HWDEP ({}) ouverte : {}",
            hwdep_path,
            hwdep_file.is_some()
        );

        let mut cfg = Self::load_saved_state().unwrap_or_default();
        for spk in &mut cfg.speakers {
            spk.ensure_8_bands();
        }
        if cfg.ui_scale < 0.8 || cfg.ui_scale > 2.0 || (cfg.ui_scale - 1.25).abs() < 0.01 {
            cfg.ui_scale = 1.10_f32;
        }
        if cfg.safe_limit_locked && cfg.master_db > -12.0 {
            cfg.master_db = -12.0;
        }
        // Sécurité auditive : bride le gain de monitoring au démarrage s'il était trop haut
        if cfg.dbx.monitor_gain_db > -6.0 {
            cfg.dbx.monitor_gain_db = -25.0;
        }

        let mut presets = Self::load_or_init_presets();
        for p in &mut presets {
            for spk in &mut p.config.speakers {
                spk.ensure_8_bands();
            }
        }

        let target_hz = cfg.clock_rate.as_hz();

        let mut app = Self {
            active_tab: ActiveTab::MixerAndRouting,
            selected_speaker_idx: 0,
            import_path_input: String::new(),
            panic_muted: false,
            show_adat1_in_dbx: false,
            cal_target: CalibrationTarget::AllActiveSpeakers,
            cal_duration_sec: 6.0,
            cal_level_db: -32.0, // Niveau de calibration doux par défaut (-32 dB)
            cal_fixed_freq_hz: 1000.0,
            sweep_child: None,
            sweep_active_until: None,
            autocal: AutoCalEngine::default(),
            eq_dsp_child: None,
            carla_child: None,
            gaming_dsp: None,
            show_full_26x26_window: false,
            full_win_mode: FullWindowMode::SubmixConsole3Rows,
            full_win_bank: ChannelBankFilter::Adat2Ada8000,
            selected_submix_output: OUT_ADAT9_AVG,
            matrix_db: [[-60.0; 26]; 52],
            presets,
            selected_preset_idx: 0,
            new_preset_name: "Mon Preset Perso".to_string(),
            card_index,
            ctl_handle,
            hwdep_file,
            peaks: HdspPeakRms::default(),
            cfg,
            loopback_child: None,
            dbx_child: None,
            adat2_state: AdatState::Unknown,
            hw_freq_hz: target_hz,
            pw_rme_rate_hz: target_hz,
            pw_virtual_rate_hz: target_hz,
            last_status_poll: Instant::now() - Duration::from_secs(5),
            status_msg: format!("RME HDSP 9652 prête sur card{} (hw:DSP)", card_index),
        };

        app.clear_entire_hardware_matrix();
        app.init_pipewire_runtime(headless_apply_only);
        app.apply_routing_matrix(true);
        app.poll_sync_status();
        app
    }

    fn detect_rme_card() -> Option<usize> {
        for idx in 0..8 {
            let hdsp_proc = format!("/proc/asound/card{}/hdsp", idx);
            if PathBuf::from(&hdsp_proc).exists() {
                return Some(idx);
            }
        }
        None
    }

    fn open_alsa_ctl(card_index: usize) -> *mut libc::c_void {
        let mut handle: *mut libc::c_void = ptr::null_mut();
        if let Ok(c_name) = CString::new("hw:DSP") {
            unsafe {
                if snd_ctl_open(&mut handle, c_name.as_ptr(), 0) >= 0 {
                    println!("[DEBUG] Contrôle matériel ALSA ouvert sur 'hw:DSP'");
                    return handle;
                }
            }
        }
        if let Ok(c_name) = CString::new(format!("hw:{}", card_index)) {
            unsafe {
                if snd_ctl_open(&mut handle, c_name.as_ptr(), 0) < 0 {
                    eprintln!(
                        "[ERREUR ALSA] Impossible d'ouvrir le contrôle sur hw:{}",
                        card_index
                    );
                    handle = ptr::null_mut();
                } else {
                    println!(
                        "[DEBUG] Contrôle matériel ALSA ouvert sur 'hw:{}'",
                        card_index
                    );
                }
            }
        }
        handle
    }

    fn channel_short_label(ch_idx: usize) -> String {
        match ch_idx {
            0..=7 => format!("A1.{}", ch_idx + 1),
            8 => "A2.1 (AV-G)".to_string(),
            9 => "A2.2 (AV-D)".to_string(),
            10 => "A2.3 (Sub3)".to_string(),
            11 => "A2.4 (Sub4)".to_string(),
            12 => "A2.5 (AR-G)".to_string(),
            13 => "A2.6 (AR-D)".to_string(),
            14 => "A2.7 (Sub7)".to_string(),
            15 => "A2.8 (Sub8)".to_string(),
            16..=23 => format!("A3.{}", ch_idx - 15),
            24 => "SPDIF L".to_string(),
            25 => "SPDIF R".to_string(),
            _ => format!("Ch {}", ch_idx + 1),
        }
    }

    fn styled_card_frame() -> egui::Frame {
        egui::Frame::none()
            .fill(egui::Color32::from_rgb(28, 32, 39))
            .stroke(egui::Stroke::new(
                1.0_f32,
                egui::Color32::from_rgb(55, 62, 74),
            ))
            .rounding(6.0_f32)
            .inner_margin(12.0_f32)
    }

    fn config_dir() -> Option<PathBuf> {
        let home = env::var("HOME").ok()?;
        let dir = PathBuf::from(home).join(".config/rme9652-totalmix");
        let _ = fs::create_dir_all(&dir);
        Some(dir)
    }

    fn state_file_path() -> Option<PathBuf> {
        Some(Self::config_dir()?.join("state.json"))
    }

    fn presets_file_path() -> Option<PathBuf> {
        Some(Self::config_dir()?.join("presets.json"))
    }

    fn load_saved_state() -> Option<SavedConfig> {
        let path = Self::state_file_path()?;
        let data = fs::read_to_string(path).ok()?;
        serde_json::from_str(&data).ok()
    }

    fn save_state(&self) {
        if let Some(path) = Self::state_file_path() {
            if let Ok(json) = serde_json::to_string_pretty(&self.cfg) {
                let _ = fs::write(&path, json);
            }
        }
    }

    fn load_or_init_presets() -> Vec<NamedPreset> {
        if let Some(path) = Self::presets_file_path() {
            if let Ok(data) = fs::read_to_string(&path) {
                if let Ok(list) = serde_json::from_str::<Vec<NamedPreset>>(&data) {
                    if !list.is_empty() {
                        return list;
                    }
                }
            }
        }

        let win_default = SavedConfig::default();

        let mut safe_low = SavedConfig::default();
        safe_low.master_db = -25.0;

        let mut cinema_71 = SavedConfig::default();
        cinema_71.mode = RoutingMode::Surround71;
        cinema_71.master_db = -18.0;

        let mut cinema_dcp = SavedConfig::default();
        cinema_dcp.mode = RoutingMode::Cinema71Dcp;
        cinema_dcp.master_db = -18.0;

        let list = vec![
            NamedPreset {
                name: "1. Config Windows d'origine (Mirror -20.0 dB)".to_string(),
                config: win_default,
            },
            NamedPreset {
                name: "2. Sécurité Bas Volume (Mirror -25 dB)".to_string(),
                config: safe_low,
            },
            NamedPreset {
                name: "3. Cinéma / Gaming 7.1 Surround -> 4.0".to_string(),
                config: cinema_71,
            },
            NamedPreset {
                name: "4. Cinéma 7.1 DCP -> 4.0".to_string(),
                config: cinema_dcp,
            },
        ];

        if let Some(path) = Self::presets_file_path() {
            if let Ok(json) = serde_json::to_string_pretty(&list) {
                let _ = fs::write(path, json);
            }
        }
        list
    }

    fn save_presets_to_disk(&self) {
        if let Some(path) = Self::presets_file_path() {
            if let Ok(json) = serde_json::to_string_pretty(&self.presets) {
                let _ = fs::write(&path, json);
                println!("[DEBUG] Presets sauvegardés dans {:?}", path);
            }
        }
    }



    fn detect_ladspa_swh_plugins() -> Option<(String, String)> {
        static CACHE: std::sync::OnceLock<Option<(String, String)>> = std::sync::OnceLock::new();
        CACHE
            .get_or_init(|| {
                let mut search_dirs: Vec<PathBuf> = Vec::new();
                if let Ok(env_path) = env::var("LADSPA_PATH") {
                    for p in env_path.split(':') {
                        if !p.is_empty() {
                            search_dirs.push(PathBuf::from(p));
                        }
                    }
                }
                if let Ok(user) = env::var("USER") {
                    search_dirs.push(PathBuf::from(format!(
                        "/etc/profiles/per-user/{}/lib/ladspa",
                        user
                    )));
                }
                search_dirs.push(PathBuf::from("/run/current-system/sw/lib/ladspa"));
                if let Ok(home) = env::var("HOME") {
                    search_dirs.push(PathBuf::from(&home).join(".nix-profile/lib/ladspa"));
                    search_dirs.push(PathBuf::from(&home).join(".ladspa"));
                }

                if let Ok(entries) = fs::read_dir("/nix/store") {
                    for entry in entries.flatten() {
                        let name = entry.file_name();
                        let name_str = name.to_string_lossy();
                        if name_str.contains("ladspa") || name_str.contains("swh-plugins") {
                            let candidate = entry.path().join("lib/ladspa");
                            if candidate.exists() {
                                search_dirs.push(candidate);
                            }
                        }
                    }
                }

                for dir in search_dirs {
                    let gate_so = dir.join("gate_1410.so");
                    let sc4m_so = dir.join("sc4m_1916.so");
                    if gate_so.exists() && sc4m_so.exists() {
                        let g = gate_so.to_string_lossy().to_string();
                        let s = sc4m_so.to_string_lossy().to_string();
                        println!(
                            "[DEBUG] [LADSPA] Plugins trouvés dans le store Nix : {} & {}",
                            g, s
                        );
                        return Some((g, s));
                    }
                }
                None
            })
            .clone()
    }

    /// Trouve le dossier contenant la vraie bibliothèque `libjack.so.0` de PipeWire dans `/nix/store`
    /// afin que Carla n'utilise jamais le `libjack.so` de JACK2 (`JackShmReadWritePtr`) !
    fn detect_pipewire_jack_lib_dir() -> Option<String> {
        static PW_JACK_CACHE: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
        PW_JACK_CACHE
            .get_or_init(|| {
                let mut candidates: Vec<PathBuf> = vec![
                    PathBuf::from("/run/current-system/sw/lib/pipewire-0.3/jack"),
                    PathBuf::from("/usr/lib/pipewire-0.3/jack"),
                    PathBuf::from("/usr/lib64/pipewire-0.3/jack"),
                ];

                if let Ok(entries) = fs::read_dir("/nix/store") {
                    for entry in entries.flatten() {
                        let name = entry.file_name();
                        let name_str = name.to_string_lossy();
                        if name_str.contains("pipewire-") && !name_str.ends_with(".drv") {
                            let p1 = entry.path().join("lib/pipewire-0.3/jack");
                            let p2 = entry.path().join("lib");
                            if p1.join("libjack.so.0").exists() {
                                candidates.insert(0, p1);
                            } else if p2.join("libjack.so.0").exists() {
                                candidates.insert(0, p2);
                            }
                        }
                    }
                }

                for dir in candidates {
                    if dir.join("libjack.so.0").exists() {
                        let s = dir.to_string_lossy().to_string();
                        println!(
                            "[DEBUG] [PIPEWIRE-JACK] Bibliothèque libjack.so.0 de PipeWire localisée dans : {}",
                            s
                        );
                        return Some(s);
                    }
                }
                None
            })
            .clone()
    }

    fn stop_gaming_spatial_dsp(&mut self) {
        if let Some(shared) = self.gaming_dsp.take() {
            shared.stop.store(true, Ordering::Relaxed);
        }
        let _ = Command::new("pkill")
            .args(["-9", "-f", "rme9652_71_sink.monitor"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = Command::new("pkill")
            .args(["-9", "-f", "channel-map=aux4,aux5,aux6,aux7"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    /// Décodeur Spatial Actif 4.0 (Sans Miroir) :
    /// - Sépare en temps réel le Non-Directionnel (L == R -> 4 enceintes plus bas)
    /// - Isole à 100% la Gauche et la Droite (0% dans le coin opposé)
    /// - Bascule dynamiquement entre Avant (AUX4/5) et Arrière (AUX6/7) sans jamais dupliquer !
    fn ensure_gaming_spatial_dsp_running(&mut self) {
        if self.cfg.mode != RoutingMode::GamingSpatial || self.panic_muted {
            self.stop_gaming_spatial_dsp();
            return;
        }

        if let Some(ref shared) = self.gaming_dsp {
            shared.update(
                self.cfg.gaming_ambient_db,
                self.cfg.gaming_rear_boost_db,
                self.cfg.gaming_rear_bias,
            );
            return;
        }

        // Coupe tout ancien process parec/pacat résiduel
        self.stop_gaming_spatial_dsp();

        let _ = Command::new("pactl")
            .args(["set-default-sink", "rme9652_71_sink"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();

        let rate = self.cfg.clock_rate.as_hz();
        let shared = Arc::new(GamingDspShared::new(
            self.cfg.gaming_ambient_db,
            self.cfg.gaming_rear_boost_db,
            self.cfg.gaming_rear_bias,
        ));
        self.gaming_dsp = Some(shared.clone());

        println!(
            "[DEBUG] [GAMING DSP 4.0] Démarrage sans résonance à {} Hz (AUX4/5 Avant, AUX6/7 Arrière)",
            rate
        );

        thread::spawn(move || {
            let rate_arg = format!("--rate={}", rate);

            let mut rec = match Command::new("parec")
                .args([
                    "--device=rme9652_71_sink.monitor",
                    "--format=float32le",
                    &rate_arg,
                    "--channels=2",
                    "--channel-map=front-left,front-right",
                    "--latency-msec=25",
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
            {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("[ERREUR GAMING DSP] Impossible de lancer parec : {}", e);
                    return;
                }
            };

            let mut play = match Command::new("pacat")
                .args([
                    "--playback",
                    "--device=alsa_output.pci-0000_05_00.0.pro-output-0",
                    "--format=float32le",
                    &rate_arg,
                    "--channels=4",
                    "--channel-map=aux4,aux5,aux6,aux7",
                    "--latency-msec=25",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("[ERREUR GAMING DSP] Impossible de lancer pacat : {}", e);
                    let _ = rec.kill();
                    return;
                }
            };

            let (Some(mut reader), Some(mut writer)) = (rec.stdout.take(), play.stdin.take())
            else {
                let _ = rec.kill();
                let _ = play.kill();
                return;
            };

            const FRAMES: usize = 256; // Blocs stables de 5.3 ms à 48 kHz (zéro glitch d'échantillonnage)
            let mut in_bytes = [0u8; FRAMES * 2 * 4];
            let mut out_bytes = [0u8; FRAMES * 4 * 4];

            // Gains interpolés échantillon par échantillon (zéro résonance de modulation !)
            let mut cur_front_l = 1.0_f32;
            let mut cur_front_r = 1.0_f32;
            let mut cur_rear_l = 0.2_f32;
            let mut cur_rear_r = 0.2_f32;
            let mut lp_l = 0.0_f32;
            let mut lp_r = 0.0_f32;

            // Constante de lissage douce par échantillon (~40 ms)
            let alpha = 1.0_f32 / (rate as f32 * 0.040).max(200.0);

            while !shared.stop.load(Ordering::Relaxed) {
                if reader.read_exact(&mut in_bytes).is_err() {
                    break;
                }

                let (amb_db, rear_boost_db, rear_bias) = shared.load();
                let amb_lin = 10.0_f32.powf(amb_db / 20.0);
                let rear_boost_lin =
                    10.0_f32.powf((rear_boost_db * 0.35).clamp(-3.0, 6.0) / 20.0);

                let mut el = 1e-7_f32;
                let mut er = 1e-7_f32;
                let mut elr = 0.0_f32;
                let mut e_low = 1e-7_f32;
                let mut e_high = 1e-7_f32;

                let mut samples_l = [0.0_f32; FRAMES];
                let mut samples_r = [0.0_f32; FRAMES];

                for i in 0..FRAMES {
                    let off = i * 8;
                    let l = f32::from_le_bytes([
                        in_bytes[off],
                        in_bytes[off + 1],
                        in_bytes[off + 2],
                        in_bytes[off + 3],
                    ]);
                    let r = f32::from_le_bytes([
                        in_bytes[off + 4],
                        in_bytes[off + 5],
                        in_bytes[off + 6],
                        in_bytes[off + 7],
                    ]);
                    samples_l[i] = l;
                    samples_r[i] = r;

                    el += l * l;
                    er += r * r;
                    elr += l * r;

                    lp_l += 0.20 * (l - lp_l);
                    lp_r += 0.20 * (r - lp_r);
                    let hp_l = l - lp_l;
                    let hp_r = r - lp_r;
                    e_low += lp_l * lp_l + lp_r * lp_r;
                    e_high += hp_l * hp_l + hp_r * hp_r;
                }

                // 1. Isolation Gauche / Droite stricte (0% dans le côté opposé)
                let pl = el / (el + er);
                let pr = er / (el + er);
                let wl = ((pl - 0.32) / 0.36).clamp(0.0, 1.0);
                let wr = ((pr - 0.32) / 0.36).clamp(0.0, 1.0);

                // 2. Détection Avant <-> Arrière (déphasage 3D + filtrage HRTF + curseur Bias)
                let norm_corr = (elr / (el * er).sqrt().max(1e-7)).clamp(-1.0, 1.0);
                let phase_cue = ((0.60 - norm_corr) / 0.90).clamp(0.0, 1.0);
                let hrtf_cue = ((e_low / (e_low + e_high * 3.0)) - 0.25).clamp(0.0, 1.0);
                let rear_ratio =
                    (0.55 * phase_cue + 0.45 * hrtf_cue + rear_bias * 0.50).clamp(0.0, 1.0);

                // Gains cibles Avant et Arrière (quand l'Arrière monte, l'Avant baisse -> pas de miroir)
                let target_fl = wl * (1.0 - rear_ratio * 0.85);
                let target_fr = wr * (1.0 - rear_ratio * 0.85);
                let target_rl = wl * (0.15 + rear_ratio * 0.85) * rear_boost_lin;
                let target_rr = wr * (0.15 + rear_ratio * 0.85) * rear_boost_lin;

                for i in 0..FRAMES {
                    // Lissage échantillon par échantillon (supprime 100% de la résonance métallique !)
                    cur_front_l += alpha * (target_fl - cur_front_l);
                    cur_front_r += alpha * (target_fr - cur_front_r);
                    cur_rear_l += alpha * (target_rl - cur_rear_l);
                    cur_rear_r += alpha * (target_rr - cur_rear_r);

                    let l = samples_l[i];
                    let r = samples_r[i];

                    // Extraction orthogonale sans filtre en peigne :
                    // - mid = ce qui est commun (non-directionnel) -> envoyé partout plus bas (amb_lin)
                    // - dir_l / dir_r = la différence directionnelle pure de chaque côté
                    let mid = 0.5 * (l + r);
                    let ambient = mid * amb_lin;
                    let dir_l = l - ambient;
                    let dir_r = r - ambient;

                    let out_fl = ambient + dir_l * cur_front_l;
                    let out_fr = ambient + dir_r * cur_front_r;
                    let out_rl = ambient * rear_boost_lin + dir_l * cur_rear_l;
                    let out_rr = ambient * rear_boost_lin + dir_r * cur_rear_r;

                    let off = i * 16;
                    out_bytes[off..off + 4].copy_from_slice(&out_fl.to_le_bytes());
                    out_bytes[off + 4..off + 8].copy_from_slice(&out_fr.to_le_bytes());
                    out_bytes[off + 8..off + 12].copy_from_slice(&out_rl.to_le_bytes());
                    out_bytes[off + 12..off + 16].copy_from_slice(&out_rr.to_le_bytes());
                }

                if writer.write_all(&out_bytes).is_err() {
                    break;
                }
            }

            let _ = rec.kill();
            let _ = rec.wait();
            let _ = play.kill();
            let _ = play.wait();
            println!("[DEBUG] [GAMING DSP 4.0] Moteur spatial arrêté.");
        });
    }

    fn ensure_rme_pro_audio_profile() -> Option<String> {
        if let Ok(out) = Command::new("pactl").args(["list", "short", "cards"]).output() {
            let stdout = String::from_utf8_lossy(&out.stdout);
            for line in stdout.lines() {
                if line.contains("pci-0000_05_00.0")
                    || line.contains("HDSP")
                    || line.contains("Hammerfall")
                {
                    if let Some(card_name) = line.split_whitespace().nth(1) {
                        let _ = Command::new("pactl")
                            .args(["set-card-profile", card_name, "pro-audio"])
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .status();
                    }
                }
            }
        }

        if let Ok(out) = Command::new("pactl").args(["list", "short", "sinks"]).output() {
            let stdout = String::from_utf8_lossy(&out.stdout);
            for line in stdout.lines() {
                let cols: Vec<&str> = line.split_whitespace().collect();
                if let Some(sink_name) = cols.get(1).copied() {
                    if sink_name.contains("pci-0000_05_00.0") {
                        return Some(sink_name.to_string());
                    }
                }
            }
        }
        None
    }

    /// Dé-mute uniquement les Sinks de la RME sans JAMAIS forcer leur volume à 100%
    fn ensure_rme_pipewire_sinks_unmuted(&self) {
        for sink in [
            "alsa_output.pci-0000_05_00.0.pro-output-0",
            "rme9652_71_sink",
        ] {
            let _ = Command::new("pactl")
                .args(["set-sink-mute", sink, "0"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }

    fn init_pipewire_runtime(&mut self, headless_apply_only: bool) {
        let _ = Command::new("pw-metadata")
            .args(["-n", "settings", "0", "clock.force-quantum", "256"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();

        self.apply_clock_rate(self.cfg.clock_rate, !headless_apply_only);
    }

    fn start_runtime_71_sink(&mut self) {
        if let Some(mut child) = self.loopback_child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }

        let _ = Command::new("pkill")
            .args(["-9", "-f", "pw-loopback"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();

        let rme_sink = Self::ensure_rme_pro_audio_profile();
        let rate_num = self.cfg.clock_rate.as_hz();

        // Même audio.position [FL..SR] des DEUX côtés de pw-loopback :
        // Empêche PipeWire channelmix de sommer FL+FR en MONO lors d'une conversion FL..SR -> AUX8..15 !
        let capture_props = format!(
            r#"{{"media.class": "Audio/Sink", "node.name": "rme9652_71_sink", "node.description": "RME 9652 Multi-Channel (7.1 / Mirror / DCP)", "audio.rate": {}, "audio.channels": 8, "audio.position": [ "FL", "FR", "FC", "LFE", "RL", "RR", "SL", "SR" ], "stream.dont-remix": true}}"#,
            rate_num
        );

        let playback_props = format!(
            r#"{{"node.name": "rme9652_71_playback", "audio.rate": {}, "audio.channels": 8, "audio.position": [ "FL", "FR", "FC", "LFE", "RL", "RR", "SL", "SR" ], "node.autoconnect": false, "stream.dont-remix": true}}"#,
            rate_num
        );

        if let Ok(child) = Command::new("pw-loopback")
            .args([
                "--channel-map=[ FL FR FC LFE RL RR SL SR ]",
                "--capture-props",
                &capture_props,
                "--playback-props",
                &playback_props,
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
        {
            self.loopback_child = Some(child);
            self.pw_virtual_rate_hz = rate_num;

            let target_sink = rme_sink
                .clone()
                .unwrap_or_else(|| "alsa_output.pci-0000_05_00.0.pro-output-0".to_string());

            thread::spawn(move || {
                let map = [
                    ("output_FL", "playback_AUX8"),
                    ("output_FR", "playback_AUX9"),
                    ("output_FC", "playback_AUX10"),
                    ("output_LFE", "playback_AUX11"),
                    ("output_RL", "playback_AUX12"),
                    ("output_RR", "playback_AUX13"),
                    ("output_SL", "playback_AUX14"),
                    ("output_SR", "playback_AUX15"),
                ];
                for wait_ms in [150_u64, 450_u64] {
                    thread::sleep(Duration::from_millis(wait_ms));
                    for (src_port, dst_port) in map {
                        let out_p = format!("rme9652_71_playback:{}", src_port);
                        let in_p = format!("{}:{}", target_sink, dst_port);
                        let _ = Command::new("pw-link")
                            .args([out_p.as_str(), in_p.as_str()])
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .status();
                    }
                }
            });

            self.ensure_rme_pipewire_sinks_unmuted();
            println!(
                "[DEBUG] Sink virtuel 7.1 'rme9652_71_sink' démarré en Stéréo/7.1 discret (1:1) à {} Hz",
                rate_num
            );
        }
    }

    fn set_as_default_system_sink(&mut self) {
        self.ensure_rme_pipewire_sinks_unmuted();
        let target_sink = if self.cfg.eq_enabled {
            "rme9652_calibrated_eq_sink"
        } else {
            "rme9652_71_sink"
        };
        let status = Command::new("pactl")
            .args(["set-default-sink", target_sink])
            .status();
        if status.map_or(false, |s| s.success()) {
            self.status_msg = format!(
                "Sortie '{}' activée comme sortie système par défaut !",
                target_sink
            );
            println!("[DEBUG] Sortie système par défaut -> {}", target_sink);
        }
    }

    fn set_dbx_as_default_system_mic(&mut self) {
        if !self.cfg.dbx.enabled {
            self.cfg.dbx.enabled = true;
            self.restart_dbx286s_dsp();
        }
        let status = Command::new("pactl")
            .args(["set-default-source", "dbx286s_virtual_mic"])
            .status();
        if status.map_or(false, |s| s.success()) {
            self.status_msg =
                "Micro 'dbx 286s Processed Mic' défini comme micro système par défaut !"
                    .to_string();
            println!("[DEBUG] Micro par défaut du système -> dbx286s_virtual_mic");
        }
    }

    fn play_safe_test_tone(&mut self) {
        println!("[DEBUG] Lancement test bruit rose sécurisé (-22 dB)");
        if self.cfg.master_db > -18.0 {
            self.cfg.master_db = -22.0;
            self.apply_routing_matrix(true);
        }
        self.ensure_rme_pipewire_sinks_unmuted();
        let _ = Command::new("speaker-test")
            .args(["-D", "pulse", "-c", "2", "-t", "pink", "-l", "1"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        self.status_msg =
            "Test Bruit Rose sécurisé lancé (1 cycle stéréo, Master protégé <= -18 dB)."
                .to_string();
    }

    fn auto_detect_active_ada8000_xlr(&mut self) {
        self.poll_peaks();
        let mut found_any = false;
        for ch in 0..8 {
            let raw_peak = self.peaks.input_peaks[8 + ch];
            let norm = Self::peak_to_norm(raw_peak);
            if norm > 0.08 {
                self.cfg.dbx.ada8000_xlr_enabled[ch] = true;
                found_any = true;
                println!(
                    "[DEBUG] [DBX] Signal détecté sur ADA8000 XLR {} (ADAT {} / AUX{}) !",
                    ch + 1,
                    ch + 9,
                    ch + 8
                );
            }
        }
        if !found_any {
            self.cfg.dbx.ada8000_xlr_enabled = [true; 8];
            self.status_msg =
                "Aucun pic fort instantané : les 8 prises XLR de l'ADA8000 (In 9..16) ont été activées !"
                    .to_string();
        } else {
            self.status_msg =
                "Prise(s) XLR active(s) sur l'ADA8000 détectée(s) et routée(s) !"
                    .to_string();
        }
        self.cfg.dbx.enabled = true;
        self.restart_dbx286s_dsp();
    }

    fn auto_detect_rta_measurement_mic(&mut self) {
        self.poll_peaks();
        let mut best_ch: Option<RtaMicInputSource> = None;
        let mut best_db = -60.0_f32;

        for ch in 0..8 {
            let db = Self::peak_to_db(self.peaks.input_peaks[8 + ch]);
            if db > best_db {
                best_db = db;
                best_ch = Some(RtaMicInputSource::Ada8000Xlr(ch));
            }
        }
        for ch in 0..8 {
            let db = Self::peak_to_db(self.peaks.input_peaks[ch]);
            if db > best_db {
                best_db = db;
                best_ch = Some(RtaMicInputSource::Adat1Xlr(ch));
            }
        }

        if let Some(found) = best_ch {
            self.cfg.rta_mic_source = found;
            self.save_state();
            let msg = format!(
                "Micro de mesure dbx RTA-M détecté sur : {} (Niveau pic : {:.1} dB)",
                found.label(),
                best_db
            );
            println!("[DEBUG] [RTA-M] {}", msg);
            self.status_msg = msg;
        } else {
            self.status_msg =
                "Tapote doucement ton micro dbx RTA-M (vérifie que le +48V est activé) et reclique sur Auto-détecter !"
                    .to_string();
        }
    }

    /// CORRIGÉ : Injecte directement le dossier `libjack.so.0` de PipeWire dans `LD_LIBRARY_PATH`
    /// et ne passe le fichier `.carxp` qu'une fois le moteur initialisé (évite `JackShmReadWritePtr` et `Engine is not initialized`) !
    fn launch_carla_fabfilter_rack(&mut self) {
        let Some(conf_dir) = Self::config_dir() else { return };
        let carxp_path = conf_dir.join("fabfilter_re20.carxp");

        let already_running = Command::new("pgrep")
            .args(["-x", "carla"])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
            || Command::new("pgrep")
                .args(["-f", ".carla-wrapped"])
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);

        if already_running {
            println!("[DEBUG] [CARLA] Carla est déjà ouvert : câblage direct des ports PipeWire !");
            self.cfg.dbx.backend = VocalDspBackend::CarlaFabFilterRack;
            self.cfg.dbx.enabled = true;
            self.restart_dbx286s_dsp();
            self.status_msg =
                "Carla déjà ouvert : tes prises XLR ont été reliées à Carla -> Micro Virtuel !"
                    .to_string();
            return;
        }

        let rate_num = self.cfg.clock_rate.as_hz();
        let mut cmd = Command::new("carla");
        cmd.env("PIPEWIRE_LATENCY", format!("256/{}", rate_num));

        // Injecte le libjack.so.0 de PipeWire en tête de LD_LIBRARY_PATH pour court-circuiter JACK2 (JackShmReadWritePtr)
        if let Some(pw_jack_lib) = Self::detect_pipewire_jack_lib_dir() {
            cmd.env("LD_LIBRARY_PATH", &pw_jack_lib);
            println!(
                "[DEBUG] [CARLA] Lancement de Carla avec LD_LIBRARY_PATH={} (PipeWire-JACK forcé)",
                pw_jack_lib
            );
        } else {
            cmd.env_remove("LD_LIBRARY_PATH");
        }

        // Ne passe le projet .carxp que s'il existe et contient un rack valide (> 64 octets)
        if carxp_path.exists() {
            if let Ok(meta) = fs::metadata(&carxp_path) {
                if meta.len() > 64 {
                    cmd.arg(&carxp_path);
                }
            }
        }

        match cmd.stdout(Stdio::null()).stderr(Stdio::inherit()).spawn() {
            Ok(child) => {
                self.carla_child = Some(child);
                self.cfg.dbx.backend = VocalDspBackend::CarlaFabFilterRack;
                self.cfg.dbx.enabled = true;
                self.restart_dbx286s_dsp();
                self.status_msg = format!(
                    "Carla démarré sur PipeWire-JACK ! Dans Carla, vérifie Engine -> Audio Driver = JACK, puis sauvegarde sous {:?}",
                    carxp_path
                );
                println!("[DEBUG] [CARLA] Hôte Carla lancé pour les plugins FabFilter.");
            }
            Err(e) => {
                self.status_msg = format!(
                    "Erreur au lancement de Carla : {}. Vérifie qu'il est bien dans home.nix.",
                    e
                );
                eprintln!("[ERREUR CARLA] {}", e);
            }
        }
    }

    fn export_eq_for_fabfilter_proq3(&mut self) {
        let Some(conf_dir) = Self::config_dir() else { return };
        let spk = &self.cfg.speakers[self.selected_speaker_idx];
        let safe_name = spk
            .name
            .replace(' ', "_")
            .replace('(', "")
            .replace(')', "");
        let out_path = conf_dir.join(format!("FabFilter_ProQ3_{}.txt", safe_name));

        let mut txt = String::new();
        txt.push_str(&format!(
            "# Calibration RME 9652 (dbx RTA-M) — Enceinte : {}\n",
            spk.name
        ));
        txt.push_str(&format!(
            "# Delay: {:.2} ms | Invert Phase: {}\n",
            spk.delay_ms, spk.invert_phase
        ));
        txt.push_str("Preamp: 0.0 dB\n");
        for (i, b) in spk.bands.iter().enumerate() {
            txt.push_str(&format!(
                "Filter {}: {} PK Fc {:.1} Hz Gain {:+.2} dB Q {:.2}\n",
                i + 1,
                if b.enabled { "ON" } else { "OFF" },
                b.freq_hz,
                b.gain_db,
                b.q
            ));
        }

        if fs::write(&out_path, txt).is_ok() {
            self.import_path_input = out_path.to_string_lossy().to_string();
            self.status_msg = format!(
                "Profil EQ 8 bandes exporté pour FabFilter Pro-Q 3 / REW dans : {:?}",
                out_path
            );
            println!("[DEBUG] [EXPORT PRO-Q3] Fichier écrit dans {:?}", out_path);
        }
    }

    /// CORRIGÉ : Ne lance qu'UN SEUL flux `pw-play` (plus de doublon +6 dB) et ne force jamais le volume système à 100%
    fn spawn_guaranteed_rme_calibration_playback(&self, wav_path: &PathBuf) -> Option<Child> {
        self.ensure_rme_pipewire_sinks_unmuted();
        let wav_str = wav_path.to_string_lossy().to_string();

        Command::new("pw-play")
            .args([
                "--target",
                "alsa_output.pci-0000_05_00.0.pro-output-0",
                "--channel-map=AUX8,AUX9",
                &wav_str,
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .ok()
    }

    fn spawn_rta_mic_recorder(&self, sample_rate: u32, wav_rec_path: &PathBuf) -> Option<Child> {
        let rec_str = wav_rec_path.to_string_lossy().to_string();
        let rate_str = sample_rate.to_string();

        match self.cfg.rta_mic_source {
            RtaMicInputSource::Ada8000Xlr(ch) => {
                let aux_map = format!("--channel-map=AUX{}", 8 + ch);
                println!(
                    "[DEBUG] [RTA-M] Capture pw-record sur RME ADA8000 XLR {} ({})",
                    ch + 1,
                    aux_map
                );
                Command::new("pw-record")
                    .args([
                        "--target",
                        "alsa_input.pci-0000_05_00.0.pro-input-0",
                        &aux_map,
                        "--rate",
                        &rate_str,
                        "--channels",
                        "1",
                        "--format",
                        "s16",
                        &rec_str,
                    ])
                    .stdout(Stdio::null())
                    .stderr(Stdio::inherit())
                    .spawn()
                    .ok()
            }
            RtaMicInputSource::Adat1Xlr(ch) => {
                let aux_map = format!("--channel-map=AUX{}", ch);
                println!(
                    "[DEBUG] [RTA-M] Capture pw-record sur RME ADAT 1 Canal {} ({})",
                    ch + 1,
                    aux_map
                );
                Command::new("pw-record")
                    .args([
                        "--target",
                        "alsa_input.pci-0000_05_00.0.pro-input-0",
                        &aux_map,
                        "--rate",
                        &rate_str,
                        "--channels",
                        "1",
                        "--format",
                        "s16",
                        &rec_str,
                    ])
                    .stdout(Stdio::null())
                    .stderr(Stdio::inherit())
                    .spawn()
                    .ok()
            }
            RtaMicInputSource::Ur22Input1 => {
                println!(
                    "[DEBUG] [RTA-M] Capture pw-record sur Steinberg UR22mkII Input 1 (Line2)"
                );
                Command::new("pw-record")
                    .args([
                        "--target",
                        "alsa_input.usb-Yamaha_Corporation_Steinberg_UR22mkII-00.HiFi__Line2__source",
                        "--rate",
                        &rate_str,
                        "--channels",
                        "1",
                        "--format",
                        "s16",
                        &rec_str,
                    ])
                    .stdout(Stdio::null())
                    .stderr(Stdio::inherit())
                    .spawn()
                    .ok()
            }
            RtaMicInputSource::Ur22Input2 => {
                println!(
                    "[DEBUG] [RTA-M] Capture pw-record sur Steinberg UR22mkII Input 2 (Line3)"
                );
                Command::new("pw-record")
                    .args([
                        "--target",
                        "alsa_input.usb-Yamaha_Corporation_Steinberg_UR22mkII-00.HiFi__Line3__source",
                        "--rate",
                        &rate_str,
                        "--channels",
                        "1",
                        "--format",
                        "s16",
                        &rec_str,
                    ])
                    .stdout(Stdio::null())
                    .stderr(Stdio::inherit())
                    .spawn()
                    .ok()
            }
        }
    }

    // =========================================================================
    // ALGORITHME D'AUTO-CALIBRATION ACOUSTIQUE MULTI-SALVES (8 BANDES + DBX RTA-M)
    // =========================================================================
    fn start_multi_burst_auto_calibration(&mut self, all_four_speakers: bool) {
        self.stop_calibration_signal();

        let queue = if all_four_speakers {
            vec![0, 1, 2, 3]
        } else {
            vec![self.selected_speaker_idx]
        };

        println!(
            "\n[DEBUG] [AUTO-CAL] === DÉMARRAGE AUTO-CALIBRATION MULTI-SALVES ({} enceinte(s) x 3 salves | Micro : {}) ===",
            queue.len(),
            self.cfg.rta_mic_source.label()
        );

        self.autocal = AutoCalEngine {
            running: true,
            speakers_queue: queue,
            current_q_idx: 0,
            current_burst: 0,
            total_bursts: 3,
            step_deadline: None,
            play_child: None,
            rec_child: None,
            accum_delay_ms: Default::default(),
            accum_polarity: [0; 4],
            accum_rms_db: Default::default(),
            accum_bands_db: Default::default(),
            log_report: Vec::new(),
        };

        self.launch_next_autocal_burst();
    }

    fn launch_next_autocal_burst(&mut self) {
        let Some(spk_idx) = self
            .autocal
            .speakers_queue
            .get(self.autocal.current_q_idx)
            .copied()
        else {
            self.finalize_multi_burst_auto_calibration();
            return;
        };

        let burst_num = self.autocal.current_burst + 1;
        let spk_name = self.cfg.speakers[spk_idx].name.clone();
        let sample_rate = self.cfg.clock_rate.as_hz();
        let burst_duration_sec = 2.2_f32;

        self.cal_target = match spk_idx {
            0 => CalibrationTarget::FrontLeftAdat9,
            1 => CalibrationTarget::FrontRightAdat10,
            2 => CalibrationTarget::RearLeftAdat13,
            _ => CalibrationTarget::RearRightAdat14,
        };
        self.apply_calibration_solo_routing();

        let wav_play_path = PathBuf::from("/tmp/rme9652_autocal_burst_play.wav");
        let wav_rec_path = PathBuf::from("/tmp/rme9652_autocal_burst_rec.wav");
        let _ = fs::remove_file(&wav_rec_path);

        Self::generate_autocal_burst_wav(
            &wav_play_path,
            sample_rate,
            burst_duration_sec,
            self.cal_level_db.clamp(-55.0, -15.0),
            burst_num,
        );

        println!(
            "[DEBUG] [AUTO-CAL] Enceinte '{}' -> Salve {}/{} à {:.1} dB (Micro dbx RTA-M sur : {})",
            spk_name,
            burst_num,
            self.autocal.total_bursts,
            self.cal_level_db,
            self.cfg.rta_mic_source.label()
        );

        self.autocal.rec_child = self.spawn_rta_mic_recorder(sample_rate, &wav_rec_path);
        self.autocal.play_child = self.spawn_guaranteed_rme_calibration_playback(&wav_play_path);

        self.autocal.step_deadline =
            Some(Instant::now() + Duration::from_secs_f32(burst_duration_sec + 0.35));

        self.status_msg = format!(
            "🎯 Auto-Calibration (dbx RTA-M) : {} — Salve {}/{} en cours ({:.0} dB)...",
            spk_name, burst_num, self.autocal.total_bursts, self.cal_level_db
        );
    }

    fn generate_autocal_burst_wav(
        path: &PathBuf,
        sample_rate: u32,
        duration_sec: f32,
        level_db: f32,
        burst_num: usize,
    ) {
        let total_frames = (sample_rate as f32 * duration_sec) as usize;
        let amp = 10.0_f32.powf(level_db / 20.0);
        let Ok(mut file) = fs::File::create(path) else { return };

        let num_channels: u16 = 2;
        let bits_per_sample: u16 = 16;
        let byte_rate = sample_rate * u32::from(num_channels) * 2;
        let block_align: u16 = 4;
        let data_size = (total_frames * 4) as u32;
        let riff_size = 36 + data_size;

        let mut buf = Vec::with_capacity(44 + data_size as usize);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&riff_size.to_le_bytes());
        buf.extend_from_slice(b"WAVEfmt ");
        buf.extend_from_slice(&16u32.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&num_channels.to_le_bytes());
        buf.extend_from_slice(&sample_rate.to_le_bytes());
        buf.extend_from_slice(&byte_rate.to_le_bytes());
        buf.extend_from_slice(&block_align.to_le_bytes());
        buf.extend_from_slice(&bits_per_sample.to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_size.to_le_bytes());

        let impulse_start = (sample_rate as usize) / 10;
        let sweep_start = (sample_rate as usize) / 5;
        let sweep_frames = total_frames.saturating_sub(sweep_start + sample_rate as usize / 20);

        let f1 = 20.0_f64;
        let f2 = 20000.0_f64;
        let t_sweep = sweep_frames as f64 / f64::from(sample_rate);
        let ln_ratio = (f2 / f1).ln();

        for n in 0..total_frames {
            let mut val = 0.0_f32;

            // Impulsion douce (plafonnée à 0.65 * amp au lieu de 1.4 * amp pour ne jamais claquer)
            if n >= impulse_start && n < impulse_start + (sample_rate as usize / 500) {
                let k = n - impulse_start;
                val = if k < (sample_rate as usize / 1000) {
                    amp * 0.65
                } else {
                    -amp * 0.45
                };
            } else if n >= sweep_start && n < sweep_start + sweep_frames {
                let ns = n - sweep_start;
                let t = ns as f64 / f64::from(sample_rate);
                let fade_len = (sample_rate as usize / 8).max(1000); // Fondu doux de 125 ms
                let fade = if ns < fade_len {
                    ns as f32 / fade_len as f32
                } else if ns + fade_len > sweep_frames {
                    (sweep_frames - ns) as f32 / fade_len as f32
                } else {
                    1.0
                };

                let phase_sweep = 2.0
                    * std::f64::consts::PI
                    * f1
                    * (t_sweep / ln_ratio)
                    * (((t / t_sweep) * ln_ratio).exp() - 1.0);
                let mut sig = phase_sweep.sin() as f32 * 0.50;

                if burst_num >= 2 {
                    let mut multi = 0.0_f32;
                    for freq in AUTOCAL_FREQS.iter().copied() {
                        let ph = 2.0 * std::f64::consts::PI * f64::from(freq) * t;
                        multi += ph.sin() as f32 * 0.025;
                    }
                    sig += multi;
                }
                val = sig * amp * fade;
            }

            let sample_i16 = (val * 32767.0).clamp(-32767.0, 32767.0) as i16;
            let bytes = sample_i16.to_le_bytes();
            buf.extend_from_slice(&bytes);
            buf.extend_from_slice(&bytes);
        }

        let _ = file.write_all(&buf);
    }

    fn analyze_recorded_autocal_burst(&mut self, spk_idx: usize) {
        let wav_rec_path = PathBuf::from("/tmp/rme9652_autocal_burst_rec.wav");
        let Ok(bytes) = fs::read(&wav_rec_path) else {
            println!("[DEBUG] [AUTO-CAL] Fichier d'enregistrement non trouvé, salve ignorée.");
            return;
        };
        if bytes.len() <= 44 {
            return;
        }

        let sample_rate = self.cfg.clock_rate.as_hz();
        let samples: Vec<f32> = bytes[44..]
            .chunks_exact(2)
            .map(|c| f32::from(i16::from_le_bytes([c[0], c[1]])) / 32768.0)
            .collect();

        if samples.len() < (sample_rate as usize / 2) {
            return;
        }

        let imp_start = (sample_rate as usize / 10).min(samples.len() - 1);
        let imp_end = (sample_rate as usize * 195 / 1000).min(samples.len());
        let mut max_abs = 0.0_f32;
        let mut max_signed = 0.0_f32;
        let mut max_idx = imp_start;

        for (i, s) in samples[imp_start..imp_end].iter().copied().enumerate() {
            if s.abs() > max_abs {
                max_abs = s.abs();
                max_signed = s;
                max_idx = imp_start + i;
            }
        }

        let raw_tof_ms = ((max_idx - imp_start) as f32 / sample_rate as f32) * 1000.0;
        let acoustic_delay_ms = (raw_tof_ms - 11.6).clamp(0.0, 35.0);
        self.autocal.accum_delay_ms[spk_idx].push(acoustic_delay_ms);
        if max_signed >= 0.0 {
            self.autocal.accum_polarity[spk_idx] += 1;
        } else {
            self.autocal.accum_polarity[spk_idx] -= 1;
        }

        let sw_start = (sample_rate as usize / 5).min(samples.len() - 1);
        let sw_slice = &samples[sw_start..];

        let mut sum_sq = 0.0_f64;
        for s in sw_slice.iter().copied() {
            sum_sq += f64::from(s) * f64::from(s);
        }
        let rms = (sum_sq / (sw_slice.len().max(1) as f64)).sqrt() as f32;
        let rms_db = 20.0 * (rms.max(1e-5)).log10();
        self.autocal.accum_rms_db[spk_idx].push(rms_db);

        let mut band_energies_db = [0.0_f32; 8];
        for (b_idx, freq_target_hz) in AUTOCAL_FREQS.iter().copied().enumerate() {
            let mut e_sum = 0.0_f64;
            for mult in [0.91_f32, 1.0_f32, 1.09_f32] {
                let f = (freq_target_hz * mult).clamp(20.0, (sample_rate as f32) * 0.45);
                e_sum += Self::goertzel_magnitude(sw_slice, f, sample_rate);
            }
            let avg_mag = (e_sum / 3.0).max(1e-7) as f32;
            let pink_tilt_comp_db = 10.0 * (freq_target_hz / 1000.0).log10();
            let rtam_comp = if self.cfg.rta_mic_compensation {
                DBX_RTAM_CAPSULE_OFFSET_DB[b_idx]
            } else {
                0.0
            };
            let band_db = 20.0 * avg_mag.log10() + pink_tilt_comp_db - rtam_comp;
            band_energies_db[b_idx] = band_db;
            self.autocal.accum_bands_db[spk_idx][b_idx].push(band_db);
        }

        println!(
            "[DEBUG] [AUTO-CAL] Salve mesurée (dbx RTA-M) sur '{}' -> RMS={:.1} dB | Délai={:.2} ms | 8 Bandes=[63Hz:{:.1}, 125Hz:{:.1}, 250Hz:{:.1}, 500Hz:{:.1}, 1k:{:.1}, 2.5k:{:.1}, 6.3k:{:.1}, 12.5k:{:.1}]",
            self.cfg.speakers[spk_idx].name,
            rms_db,
            acoustic_delay_ms,
            band_energies_db[0],
            band_energies_db[1],
            band_energies_db[2],
            band_energies_db[3],
            band_energies_db[4],
            band_energies_db[5],
            band_energies_db[6],
            band_energies_db[7]
        );
    }

    fn goertzel_magnitude(samples: &[f32], target_freq: f32, sample_rate: u32) -> f64 {
        let n = samples.len();
        if n == 0 {
            return 0.0;
        }
        let k = (0.5 + ((n as f32 * target_freq) / sample_rate as f32)).floor();
        let omega = (2.0 * std::f64::consts::PI * f64::from(k)) / (n as f64);
        let coeff = 2.0 * omega.cos();
        let mut q1 = 0.0_f64;
        let mut q2 = 0.0_f64;

        for x in samples.iter().copied() {
            let q0 = coeff * q1 - q2 + f64::from(x);
            q2 = q1;
            q1 = q0;
        }
        let mag_sq = q1 * q1 + q2 * q2 - q1 * q2 * coeff;
        (mag_sq.max(0.0).sqrt()) / (n as f64)
    }

    fn finalize_multi_burst_auto_calibration(&mut self) {
        self.autocal.running = false;
        self.cal_target = CalibrationTarget::AllActiveSpeakers;
        self.apply_routing_matrix(false);

        let mut avg_delays = [0.0_f32; 4];
        let mut max_delay = 0.0_f32;
        for spk_idx in self.autocal.speakers_queue.iter().copied() {
            let v = &self.autocal.accum_delay_ms[spk_idx];
            if !v.is_empty() {
                let mean = v.iter().sum::<f32>() / (v.len() as f32);
                avg_delays[spk_idx] = mean;
                if mean > max_delay {
                    max_delay = mean;
                }
            }
        }

        let target_curve_offset = [1.8_f32, 1.0, 0.0, 0.0, 0.0, -0.3, -1.0, -1.8];

        for spk_idx in self.autocal.speakers_queue.iter().copied() {
            let mut mean_bands = [0.0_f32; 8];
            for b in 0..8 {
                let vals = &self.autocal.accum_bands_db[spk_idx][b];
                if !vals.is_empty() {
                    mean_bands[b] = vals.iter().sum::<f32>() / (vals.len() as f32);
                }
            }

            let ref_1khz = mean_bands[4];
            let spk = &mut self.cfg.speakers[spk_idx];
            spk.ensure_8_bands();

            spk.delay_ms = (max_delay - avg_delays[spk_idx]).clamp(0.0, 30.0);
            spk.invert_phase = self.autocal.accum_polarity[spk_idx] < 0;

            for b in 0..8 {
                let measured_rel = mean_bands[b] - ref_1khz;
                let desired_rel = target_curve_offset[b];
                let raw_corr = (desired_rel - measured_rel) * 0.75;
                let safe_gain = raw_corr.clamp(-10.0, 4.5);

                spk.bands[b].enabled = true;
                spk.bands[b].freq_hz = AUTOCAL_FREQS[b];
                spk.bands[b].gain_db = (safe_gain * 10.0).round() / 10.0;
                spk.bands[b].q = if safe_gain < -2.0 { 2.2 } else { 1.2 };
            }

            let summary = format!(
                "✔ {} : Délai={:.2} ms | Phase={} | EQ 8 Bandes=[63:{:+.1}, 125:{:+.1}, 250:{:+.1}, 500:{:+.1}, 1k:{:+.1}, 2.5k:{:+.1}, 6.3k:{:+.1}, 12.5k:{:+.1} dB]",
                spk.name,
                spk.delay_ms,
                if spk.invert_phase { "180°" } else { "0°" },
                spk.bands[0].gain_db,
                spk.bands[1].gain_db,
                spk.bands[2].gain_db,
                spk.bands[3].gain_db,
                spk.bands[4].gain_db,
                spk.bands[5].gain_db,
                spk.bands[6].gain_db,
                spk.bands[7].gain_db
            );
            println!("[DEBUG] [AUTO-CAL] {}", summary);
            self.autocal.log_report.push(summary);
        }

        self.cfg.eq_enabled = true;
        self.save_state();
        self.restart_output_eq_dsp();
        self.status_msg =
            "✅ Auto-Calibration 8 Bandes (dbx RTA-M) terminée et appliquée au DSP de sortie !"
                .to_string();
    }

    fn poll_autocal_step(&mut self) {
        if !self.autocal.running {
            return;
        }
        let Some(deadline) = self.autocal.step_deadline else { return };
        if Instant::now() < deadline {
            return;
        }

        if let Some(mut c) = self.autocal.play_child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        if let Some(mut c) = self.autocal.rec_child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }

        if let Some(spk_idx) = self
            .autocal
            .speakers_queue
            .get(self.autocal.current_q_idx)
            .copied()
        {
            self.analyze_recorded_autocal_burst(spk_idx);
        }

        self.autocal.current_burst += 1;
        if self.autocal.current_burst >= self.autocal.total_bursts {
            self.autocal.current_burst = 0;
            self.autocal.current_q_idx += 1;
        }

        self.launch_next_autocal_burst();
    }

    fn restart_output_eq_dsp(&mut self) {
        if let Some(mut child) = self.eq_dsp_child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = Command::new("pkill")
            .args(["-9", "-f", "speakers-eq-filter-chain.conf"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();

        if !self.cfg.eq_enabled {
            println!("[DEBUG] DSP d'égalisation 8 bandes des sorties désactivé.");
            self.save_state();
            return;
        }

        let Some(conf_dir) = Self::config_dir() else { return };
        let conf_path = conf_dir.join("speakers-eq-filter-chain.conf");
        let rate_num = self.cfg.clock_rate.as_hz();

        self.cfg.speakers[self.selected_speaker_idx].ensure_8_bands();
        let b = &self.cfg.speakers[self.selected_speaker_idx].bands;

        let mut nodes_str = String::new();
        let mut links_str = String::new();

        // Deux vraies chaînes indépendantes (Gauche = eq_l_b1..8, Droite = eq_r_b1..8)
        for ch_prefix in ["eq_l", "eq_r"] {
            for i in 0..8 {
                let gain = if b[i].enabled { b[i].gain_db } else { 0.0 };
                nodes_str.push_str(&format!(
                    r#"                    {{
                        type    = builtin
                        name    = {prefix}_b{idx}
                        label   = bq_peaking
                        control = {{ "Freq" = {freq:.1} "Q" = {q:.2} "Gain" = {gain:.2} }}
                    }}
"#,
                    prefix = ch_prefix,
                    idx = i + 1,
                    freq = b[i].freq_hz,
                    q = b[i].q,
                    gain = gain
                ));
                if i < 7 {
                    links_str.push_str(&format!(
                        r#"                    {{ output = "{prefix}_b{}:Out" input = "{prefix}_b{}:In" }}
"#,
                        i + 1,
                        i + 2,
                        prefix = ch_prefix
                    ));
                }
            }
        }

        let filter_conf = format!(
            r#"context.properties = {{
    log.level = 0
    default.clock.rate = {rate_num}
}}

context.spa-libs = {{
    audio.convert.* = audioconvert/libspa-audioconvert
    support.*       = support/libspa-support
}}

context.modules = [
    {{ name = libpipewire-module-rt
      args = {{ nice.level = -11 }}
      flags = [ ifexists nofail ]
    }}
    {{ name = libpipewire-module-protocol-native }}
    {{ name = libpipewire-module-client-node }}
    {{ name = libpipewire-module-client-device }}
    {{ name = libpipewire-module-adapter }}
    {{
        name = libpipewire-module-filter-chain
        args = {{
            node.description = "RME 9652 Calibrated 8-Band EQ Output"
            media.name       = "RME 9652 Room EQ 8-Band"
            filter.graph = {{
                nodes = [
{nodes_str}                ]
                links = [
{links_str}                ]
                inputs  = [ "eq_l_b1:In"  "eq_r_b1:In" ]
                outputs = [ "eq_l_b8:Out" "eq_r_b8:Out" ]
            }}
            audio.rate     = {rate_num}
            audio.channels = 2
            audio.position = [ FL FR ]
            capture.props = {{
                node.name        = "rme9652_calibrated_eq_sink"
                node.description = "RME 9652 Calibrated EQ (Sortie Calibrée 8 Bandes)"
                media.class      = "Audio/Sink"
            }}
            playback.props = {{
                node.name     = "rme9652_calibrated_eq_playback"
                target.object = "rme9652_71_sink"
            }}
        }}
    }}
]
"#,
            rate_num = rate_num,
            nodes_str = nodes_str,
            links_str = links_str
        );

        if fs::write(&conf_path, &filter_conf).is_ok() {
            if let Ok(child) = Command::new("pipewire")
                .args(["-c", &conf_path.to_string_lossy()])
                .stdout(Stdio::null())
                .stderr(Stdio::inherit())
                .spawn()
            {
                self.eq_dsp_child = Some(child);
                println!(
                    "[DEBUG] DSP d'égalisation 8 bandes Stéréo 'rme9652_calibrated_eq_sink' actif à {} Hz.",
                    rate_num
                );
            }
        }
        self.save_state();
    }

    fn start_calibration_signal(&mut self, is_log_sweep: bool) {
        self.stop_calibration_signal();

        let sample_rate = self.cfg.clock_rate.as_hz();
        let duration = self.cal_duration_sec.clamp(2.0, 20.0);
        let total_frames = (sample_rate as f32 * duration) as usize;
        let amp = 10.0_f32.powf(self.cal_level_db.clamp(-55.0, -15.0) / 20.0);

        let wav_path = PathBuf::from("/tmp/rme9652_calibration_sweep.wav");
        let Ok(mut file) = fs::File::create(&wav_path) else {
            self.status_msg =
                "Erreur : impossible de créer le fichier WAV temporaire.".to_string();
            return;
        };

        let num_channels: u16 = 2;
        let bits_per_sample: u16 = 16;
        let byte_rate = sample_rate * u32::from(num_channels) * u32::from(bits_per_sample / 8);
        let block_align = num_channels * (bits_per_sample / 8);
        let data_size = (total_frames * usize::from(block_align)) as u32;
        let riff_size = 36 + data_size;

        let mut buf = Vec::with_capacity(44 + data_size as usize);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&riff_size.to_le_bytes());
        buf.extend_from_slice(b"WAVEfmt ");
        buf.extend_from_slice(&16u32.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&num_channels.to_le_bytes());
        buf.extend_from_slice(&sample_rate.to_le_bytes());
        buf.extend_from_slice(&byte_rate.to_le_bytes());
        buf.extend_from_slice(&block_align.to_le_bytes());
        buf.extend_from_slice(&bits_per_sample.to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_size.to_le_bytes());

        let f1 = 20.0_f64;
        let f2 = 20000.0_f64;
        let t_total = f64::from(duration);
        let ln_ratio = (f2 / f1).ln();
        let fade_frames = (sample_rate as usize / 20).max(1);

        for n in 0..total_frames {
            let t = n as f64 / f64::from(sample_rate);
            let env = if n < fade_frames {
                n as f32 / fade_frames as f32
            } else if n > total_frames.saturating_sub(fade_frames) {
                (total_frames - n) as f32 / fade_frames as f32
            } else {
                1.0
            };

            let phase = if is_log_sweep {
                2.0 * std::f64::consts::PI
                    * f1
                    * (t_total / ln_ratio)
                    * (((t / t_total) * ln_ratio).exp() - 1.0)
            } else {
                2.0 * std::f64::consts::PI * f64::from(self.cal_fixed_freq_hz) * t
            };

            let sample_f = (phase.sin() as f32) * amp * env;
            let sample_i16 = (sample_f * 32767.0).clamp(-32767.0, 32767.0) as i16;
            let bytes = sample_i16.to_le_bytes();
            buf.extend_from_slice(&bytes);
            buf.extend_from_slice(&bytes);
        }

        let _ = file.write_all(&buf);
        self.apply_calibration_solo_routing();

        if let Some(c) = self.spawn_guaranteed_rme_calibration_playback(&wav_path) {
            self.sweep_child = Some(c);
            self.sweep_active_until =
                Some(Instant::now() + Duration::from_secs_f32(duration + 0.3));
            println!(
                "[DEBUG] Signal de calibration doux envoyé aux sorties RME (log_sweep={}, durée={}s, niveau={} dB, cible={:?})",
                is_log_sweep, duration, self.cal_level_db, self.cal_target
            );
            self.status_msg = if is_log_sweep {
                format!(
                    "🔊 Sweep doux 20 Hz -> 20 000 Hz en lecture ({:.0}s à {:.1} dB, cible {:?})...",
                    duration, self.cal_level_db, self.cal_target
                )
            } else {
                format!(
                    "🔊 Tonalité fixe {:.0} Hz en lecture ({:.0}s à {:.1} dB, cible {:?})...",
                    self.cal_fixed_freq_hz, duration, self.cal_level_db, self.cal_target
                )
            };
        }
    }

    fn apply_calibration_solo_routing(&mut self) {
        self.clear_ada8000_outputs();
        let db_front = self.cfg.master_db + self.cfg.front_trim_db;
        let db_rear = self.cfg.master_db + self.cfg.rear_trim_db;

        match self.cal_target {
            CalibrationTarget::AllActiveSpeakers => {
                self.set_matrix_point_db(PB_9_FL, OUT_ADAT9_AVG, db_front);
                self.set_matrix_point_db(PB_10_FR, OUT_ADAT10_AVD, db_front);
                self.set_matrix_point_db(PB_9_FL, OUT_ADAT13_ARG, db_rear);
                self.set_matrix_point_db(PB_10_FR, OUT_ADAT14_ARD, db_rear);
            }
            CalibrationTarget::FrontLeftAdat9 => {
                self.set_matrix_point_db(PB_9_FL, OUT_ADAT9_AVG, db_front);
            }
            CalibrationTarget::FrontRightAdat10 => {
                self.set_matrix_point_db(PB_9_FL, OUT_ADAT10_AVD, db_front);
                self.set_matrix_point_db(PB_10_FR, OUT_ADAT10_AVD, db_front);
            }
            CalibrationTarget::RearLeftAdat13 => {
                self.set_matrix_point_db(PB_9_FL, OUT_ADAT13_ARG, db_rear);
            }
            CalibrationTarget::RearRightAdat14 => {
                self.set_matrix_point_db(PB_9_FL, OUT_ADAT14_ARD, db_rear);
                self.set_matrix_point_db(PB_10_FR, OUT_ADAT14_ARD, db_rear);
            }
        }
    }

    fn stop_calibration_signal(&mut self) {
        if let Some(mut child) = self.sweep_child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(mut child) = self.autocal.play_child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(mut child) = self.autocal.rec_child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.autocal.running = false;
        if self.sweep_active_until.is_some() {
            self.sweep_active_until = None;
            self.apply_routing_matrix(false);
            println!("[DEBUG] Fin du signal de calibration : matrice normale restaurée.");
            self.status_msg =
                "Calibration terminée : matrice de routage normale restaurée.".to_string();
        }
    }

    fn restart_dbx286s_dsp(&mut self) {
        if let Some(mut child) = self.dbx_child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }

        let _ = Command::new("pkill")
            .args(["-9", "-f", "dbx286s-filter-chain.conf"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        
        // Met à jour immédiatement le gain matériel du retour monitoring (PB_3_MON_L / PB_4_MON_R) dans le FPGA
        self.apply_routing_matrix(false);

        if !self.cfg.dbx.enabled {
            self.status_msg = "Processeur vocal RE20 désactivé.".to_string();
            println!("[DEBUG] [VOCAL DSP] Processeur vocal arrêté.");
            self.save_state();
            return;
        }

        let Some(conf_dir) = Self::config_dir() else { return };
        let conf_path = conf_dir.join("dbx286s-filter-chain.conf");

        let rate_num = self.cfg.clock_rate.as_hz();
        let hp_freq = if self.cfg.dbx.highpass_80hz { 80.0 } else { 20.0 };
        let (lf_freq, lf_q) = if self.cfg.dbx.deep_bass_65hz {
            (65.0, 0.9)
        } else {
            (85.0, 1.2)
        };
        let lf_boost_db = self.cfg.dbx.enhancer_lf_detail * 0.75;
        let mud_cut_db = -(self.cfg.dbx.enhancer_lf_detail * 0.55);
        let deess_cut_db = -(self.cfg.dbx.deesser_amount * 1.1);
        let hf_shelf_db = self.cfg.dbx.enhancer_hf_detail * 0.9;
        // Gain de compensation doux (pas de sur-amplification brutale)
        let makeup_db = (self.cfg.dbx.preamp_gain_db + (self.cfg.dbx.comp_drive * 0.25))
            .clamp(-12.0, 10.0);

        let (channels_num, pos_array) = match self.cfg.dbx.stereo_mode {
            DbxStereoMode::MonoSingleCh => (1, "[ MONO ]"),
            DbxStereoMode::MonoDualCentered | DbxStereoMode::StereoTwoXlr => (2, "[ FL FR ]"),
        };

        let ladspa_paths = if self.cfg.dbx.backend == VocalDspBackend::LadspaRealPlugins {
            Self::detect_ladspa_swh_plugins()
        } else {
            None
        };

        let graph_section = if self.cfg.dbx.backend == VocalDspBackend::CarlaFabFilterRack {
            r#"                nodes = [
                    {
                        type    = builtin
                        name    = passthrough_eq
                        label   = bq_peaking
                        control = { "Freq" = 1000.0 "Q" = 1.0 "Gain" = 0.0 }
                    }
                ]"#
            .to_string()
        } else if let Some((gate_so, sc4m_so)) = ladspa_paths {
            let comp_thresh = -12.0 - (self.cfg.dbx.comp_drive * 2.0);
            let comp_ratio = 1.5 + (self.cfg.dbx.comp_density * 0.5);
            format!(
                r#"                nodes = [
                    {{
                        type    = builtin
                        name    = dbx_hp
                        label   = bq_highpass
                        control = {{ "Freq" = {hp_freq:.1} "Q" = 0.707 "Gain" = 0.0 }}
                    }}
                    {{
                        type    = ladspa
                        name    = dbx_real_gate
                        plugin  = "{gate_so}"
                        label   = "gate"
                        control = {{
                            "Threshold (dB)" = {gate_thresh:.1}
                            "Attack (ms)"    = 4.0
                            "Hold (ms)"      = 90.0
                            "Decay (ms)"     = 180.0
                            "Range (dB)"     = -35.0
                        }}
                    }}
                    {{
                        type    = ladspa
                        name    = dbx_real_comp
                        plugin  = "{sc4m_so}"
                        label   = "sc4m"
                        control = {{
                            "RMS/peak"             = 1.0
                            "Attack time (ms)"     = 12.0
                            "Release time (ms)"    = 140.0
                            "Threshold level (dB)" = {comp_thresh:.1}
                            "Ratio (1:n)"          = {comp_ratio:.2}
                            "Knee radius (dB)"     = 8.5
                            "Makeup gain (dB)"     = {makeup_db:.1}
                        }}
                    }}
                    {{
                        type    = builtin
                        name    = dbx_lf_punch
                        label   = bq_peaking
                        control = {{ "Freq" = {lf_freq:.1} "Q" = {lf_q:.2} "Gain" = {lf_boost_db:.2} }}
                    }}
                    {{
                        type    = builtin
                        name    = dbx_mud_cut
                        label   = bq_peaking
                        control = {{ "Freq" = 250.0 "Q" = 1.8 "Gain" = {mud_cut_db:.2} }}
                    }}
                    {{
                        type    = builtin
                        name    = dbx_deesser
                        label   = bq_peaking
                        control = {{ "Freq" = {deess_freq:.1} "Q" = 3.5 "Gain" = {deess_cut_db:.2} }}
                    }}
                    {{
                        type    = builtin
                        name    = dbx_hf_detail
                        label   = bq_highshelf
                        control = {{ "Freq" = 7500.0 "Q" = 0.707 "Gain" = {hf_shelf_db:.2} }}
                    }}
                ]
                links = [
                    {{ output = "dbx_hp:Out"           input = "dbx_real_gate:Input" }}
                    {{ output = "dbx_real_gate:Output" input = "dbx_real_comp:Input" }}
                    {{ output = "dbx_real_comp:Output" input = "dbx_lf_punch:In" }}
                    {{ output = "dbx_lf_punch:Out"     input = "dbx_mud_cut:In" }}
                    {{ output = "dbx_mud_cut:Out"      input = "dbx_deesser:In" }}
                    {{ output = "dbx_deesser:Out"      input = "dbx_hf_detail:In" }}
                ]"#,
                hp_freq = hp_freq,
                gate_so = gate_so,
                gate_thresh = self.cfg.dbx.gate_threshold_db,
                sc4m_so = sc4m_so,
                comp_thresh = comp_thresh,
                comp_ratio = comp_ratio,
                makeup_db = makeup_db.clamp(0.0, 12.0),
                lf_freq = lf_freq,
                lf_q = lf_q,
                lf_boost_db = lf_boost_db,
                mud_cut_db = mud_cut_db,
                deess_freq = self.cfg.dbx.deesser_freq_hz,
                deess_cut_db = deess_cut_db,
                hf_shelf_db = hf_shelf_db,
            )
        } else {
            format!(
                r#"                nodes = [
                    {{
                        type    = builtin
                        name    = dbx_hp
                        label   = bq_highpass
                        control = {{ "Freq" = {hp_freq:.1} "Q" = 0.707 "Gain" = 0.0 }}
                    }}
                    {{
                        type    = builtin
                        name    = dbx_lf_punch
                        label   = bq_peaking
                        control = {{ "Freq" = {lf_freq:.1} "Q" = {lf_q:.2} "Gain" = {lf_boost_db:.2} }}
                    }}
                    {{
                        type    = builtin
                        name    = dbx_mud_cut
                        label   = bq_peaking
                        control = {{ "Freq" = 250.0 "Q" = 1.8 "Gain" = {mud_cut_db:.2} }}
                    }}
                    {{
                        type    = builtin
                        name    = dbx_deesser
                        label   = bq_peaking
                        control = {{ "Freq" = {deess_freq:.1} "Q" = 3.5 "Gain" = {deess_cut_db:.2} }}
                    }}
                    {{
                        type    = builtin
                        name    = dbx_hf_detail
                        label   = bq_highshelf
                        control = {{ "Freq" = 7500.0 "Q" = 0.707 "Gain" = {hf_shelf_db:.2} }}
                    }}
                ]
                links = [
                    {{ output = "dbx_hp:Out"       input = "dbx_lf_punch:In" }}
                    {{ output = "dbx_lf_punch:Out" input = "dbx_mud_cut:In" }}
                    {{ output = "dbx_mud_cut:Out"  input = "dbx_deesser:In" }}
                    {{ output = "dbx_deesser:Out"  input = "dbx_hf_detail:In" }}
                ]"#,
                hp_freq = hp_freq,
                lf_freq = lf_freq,
                lf_q = lf_q,
                lf_boost_db = lf_boost_db,
                mud_cut_db = mud_cut_db,
                deess_freq = self.cfg.dbx.deesser_freq_hz,
                deess_cut_db = deess_cut_db,
                hf_shelf_db = hf_shelf_db,
            )
        };

        let filter_conf = format!(
            r#"context.properties = {{
    log.level = 0
    default.clock.rate = {rate_num}
}}

context.spa-libs = {{
    audio.convert.* = audioconvert/libspa-audioconvert
    support.*       = support/libspa-support
}}

context.modules = [
    {{ name = libpipewire-module-rt
      args = {{ nice.level = -11 }}
      flags = [ ifexists nofail ]
    }}
    {{ name = libpipewire-module-protocol-native }}
    {{ name = libpipewire-module-client-node }}
    {{ name = libpipewire-module-client-device }}
    {{ name = libpipewire-module-adapter }}
    {{
        name = libpipewire-module-filter-chain
        args = {{
            node.description = "dbx 286s Processed Mic"
            media.name       = "dbx 286s Voice Processor"
            filter.graph = {{
{graph_section}
            }}
            audio.rate     = {rate_num}
            audio.channels = {channels_num}
            audio.position = {pos_array}
            capture.props = {{
                node.name        = "dbx286s_capture_input"
                node.autoconnect = false
                stream.dont-remix = true
            }}
            playback.props = {{
                node.name        = "dbx286s_virtual_mic"
                node.description = "dbx 286s Processed Mic"
                node.nick        = "dbx 286s Processed Mic"
                media.class      = "Audio/Source"
                device.class     = "sound"
            }}
        }}
    }}
]
"#,
            rate_num = rate_num,
            channels_num = channels_num,
            pos_array = pos_array,
            graph_section = graph_section,
        );

        let mut selected_ports: Vec<String> = Vec::new();
        for ch in 0..8 {
            if self.cfg.dbx.ada8000_xlr_enabled[ch] {
                selected_ports.push(format!(
                    "alsa_input.pci-0000_05_00.0.pro-input-0:capture_AUX{}",
                    8 + ch
                ));
            }
        }
        for ch in 0..8 {
            if self.cfg.dbx.adat1_xlr_enabled[ch] {
                selected_ports.push(format!(
                    "alsa_input.pci-0000_05_00.0.pro-input-0:capture_AUX{}",
                    ch
                ));
            }
        }
        if self.cfg.dbx.ur22_xlr1_enabled {
            selected_ports.push(
                "alsa_input.usb-Yamaha_Corporation_Steinberg_UR22mkII-00.HiFi__Line2__source:capture_MONO"
                    .to_string(),
            );
        }
        if self.cfg.dbx.ur22_xlr2_enabled {
            selected_ports.push(
                "alsa_input.usb-Yamaha_Corporation_Steinberg_UR22mkII-00.HiFi__Line3__source:capture_MONO"
                    .to_string(),
            );
        }

        let stereo_mode = self.cfg.dbx.stereo_mode;
        let monitor_to_rme = self.cfg.dbx.monitor_to_rme_speakers;
        let backend_mode = self.cfg.dbx.backend;
        let carla_prefix = self.cfg.dbx.carla_node_prefix.trim().to_string();

        if fs::write(&conf_path, &filter_conf).is_ok() {
            if let Ok(child) = Command::new("pipewire")
                .args(["-c", &conf_path.to_string_lossy()])
                .stdout(Stdio::null())
                .stderr(Stdio::inherit())
                .spawn()
            {
                self.dbx_child = Some(child);
                println!(
                    "[DEBUG] [VOCAL DSP] Démarré (Backend={:?}, Mode={:?}, {} entrée(s) XLR : {:?})",
                    backend_mode,
                    stereo_mode,
                    selected_ports.len(),
                    selected_ports
                );

                let ports_clone = selected_ports.clone();
                thread::spawn(move || {
                    let max_attempts = if backend_mode == VocalDspBackend::CarlaFabFilterRack {
                        16
                    } else {
                        2
                    };

                    for attempt in 0..max_attempts {
                        thread::sleep(Duration::from_millis(if attempt == 0 { 250 } else { 550 }));

                        // Si le monitoring sur la RME est activé, on le route vers AUX2 / AUX3 (PB_3_MON_L / PB_4_MON_R)
                        // dont le volume est atténué matériellement dans le FPGA RME par `monitor_gain_db` (-25 dB par défaut) !
                        if monitor_to_rme {
                            match stereo_mode {
                                DbxStereoMode::MonoSingleCh => {
                                    let _ = Command::new("pw-link")
                                        .args([
                                            "dbx286s_virtual_mic:capture_MONO",
                                            "alsa_output.pci-0000_05_00.0.pro-output-0:playback_AUX2",
                                        ])
                                        .stdout(Stdio::null())
                                        .stderr(Stdio::null())
                                        .status();
                                    let _ = Command::new("pw-link")
                                        .args([
                                            "dbx286s_virtual_mic:capture_MONO",
                                            "alsa_output.pci-0000_05_00.0.pro-output-0:playback_AUX3",
                                        ])
                                        .stdout(Stdio::null())
                                        .stderr(Stdio::null())
                                        .status();
                                }
                                _ => {
                                    let _ = Command::new("pw-link")
                                        .args([
                                            "dbx286s_virtual_mic:capture_FL",
                                            "alsa_output.pci-0000_05_00.0.pro-output-0:playback_AUX2",
                                        ])
                                        .stdout(Stdio::null())
                                        .stderr(Stdio::null())
                                        .status();
                                    let _ = Command::new("pw-link")
                                        .args([
                                            "dbx286s_virtual_mic:capture_FR",
                                            "alsa_output.pci-0000_05_00.0.pro-output-0:playback_AUX3",
                                        ])
                                        .stdout(Stdio::null())
                                        .stderr(Stdio::null())
                                        .status();
                                }
                            }
                        }

                        if backend_mode == VocalDspBackend::CarlaFabFilterRack {
                            let all_inputs = Command::new("pw-link")
                                .arg("-i")
                                .output()
                                .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
                                .unwrap_or_default();
                            let all_outputs = Command::new("pw-link")
                                .arg("-o")
                                .output()
                                .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
                                .unwrap_or_default();

                            let carla_in_ports: Vec<String> = all_inputs
                                .lines()
                                .map(str::trim)
                                .filter(|l| {
                                    (l.starts_with(&format!("{}:", carla_prefix))
                                        || l.to_lowercase().starts_with("carla")
                                        || l.contains("FabFilter"))
                                        && !l.contains("events-in")
                                        && !l.contains("midi")
                                })
                                .map(String::from)
                                .collect();

                            let carla_out_ports: Vec<String> = all_outputs
                                .lines()
                                .map(str::trim)
                                .filter(|l| {
                                    (l.starts_with(&format!("{}:", carla_prefix))
                                        || l.to_lowercase().starts_with("carla")
                                        || l.contains("FabFilter"))
                                        && !l.contains("events-out")
                                        && !l.contains("midi")
                                })
                                .map(String::from)
                                .collect();

                            if carla_in_ports.is_empty() || carla_out_ports.is_empty() {
                                continue;
                            }

                            println!(
                                "[DEBUG] [CARLA] Ports détectés -> Entrées: {:?} | Sorties: {:?}",
                                carla_in_ports, carla_out_ports
                            );

                            for (idx, src_port) in ports_clone.iter().enumerate() {
                                match stereo_mode {
                                    DbxStereoMode::MonoSingleCh
                                    | DbxStereoMode::MonoDualCentered => {
                                        for c_in in carla_in_ports.iter().take(2) {
                                            let _ = Command::new("pw-link")
                                                .args([src_port.as_str(), c_in.as_str()])
                                                .stdout(Stdio::null())
                                                .stderr(Stdio::null())
                                                .status();
                                        }
                                    }
                                    DbxStereoMode::StereoTwoXlr => {
                                        let target_idx = (idx % 2).min(carla_in_ports.len() - 1);
                                        let _ = Command::new("pw-link")
                                            .args([
                                                src_port.as_str(),
                                                carla_in_ports[target_idx].as_str(),
                                            ])
                                            .stdout(Stdio::null())
                                            .stderr(Stdio::null())
                                            .status();
                                    }
                                }
                            }

                            if let Some(out_l) = carla_out_ports.first() {
                                let out_r = carla_out_ports.get(1).unwrap_or(out_l);
                                match stereo_mode {
                                    DbxStereoMode::MonoSingleCh => {
                                        let _ = Command::new("pw-link")
                                            .args([
                                                out_l.as_str(),
                                                "dbx286s_capture_input:input_MONO",
                                            ])
                                            .stdout(Stdio::null())
                                            .stderr(Stdio::null())
                                            .status();
                                    }
                                    _ => {
                                        let _ = Command::new("pw-link")
                                            .args([
                                                out_l.as_str(),
                                                "dbx286s_capture_input:input_FL",
                                            ])
                                            .stdout(Stdio::null())
                                            .stderr(Stdio::null())
                                            .status();
                                        let _ = Command::new("pw-link")
                                            .args([
                                                out_r.as_str(),
                                                "dbx286s_capture_input:input_FR",
                                            ])
                                            .stdout(Stdio::null())
                                            .stderr(Stdio::null())
                                            .status();
                                    }
                                }
                            }
                            break;
                        } else {
                            for (idx, src_port) in ports_clone.iter().enumerate() {
                                match stereo_mode {
                                    DbxStereoMode::MonoSingleCh => {
                                        let _ = Command::new("pw-link")
                                            .args([
                                                src_port.as_str(),
                                                "dbx286s_capture_input:input_MONO",
                                            ])
                                            .stdout(Stdio::null())
                                            .stderr(Stdio::null())
                                            .status();
                                    }
                                    DbxStereoMode::MonoDualCentered => {
                                        let _ = Command::new("pw-link")
                                            .args([
                                                src_port.as_str(),
                                                "dbx286s_capture_input:input_FL",
                                            ])
                                            .stdout(Stdio::null())
                                            .stderr(Stdio::null())
                                            .status();
                                        let _ = Command::new("pw-link")
                                            .args([
                                                src_port.as_str(),
                                                "dbx286s_capture_input:input_FR",
                                            ])
                                            .stdout(Stdio::null())
                                            .stderr(Stdio::null())
                                            .status();
                                    }
                                    DbxStereoMode::StereoTwoXlr => {
                                        let dst_port = if idx % 2 == 0 {
                                            "dbx286s_capture_input:input_FL"
                                        } else {
                                            "dbx286s_capture_input:input_FR"
                                        };
                                        let _ = Command::new("pw-link")
                                            .args([src_port.as_str(), dst_port])
                                            .stdout(Stdio::null())
                                            .stderr(Stdio::null())
                                            .status();
                                    }
                                }
                            }
                        }
                    }
                });

                self.status_msg = format!(
                    "DSP Vocal actif (Moteur {:?}, {} prise(s) XLR connectée(s)) !",
                    backend_mode,
                    selected_ports.len()
                );
            }
        }
        self.save_state();
    }

    fn apply_re20_velvet_night_preset(&mut self) {
        println!("[DEBUG] Application du préréglage RE20 'Radio Nocturne / Voix de Velours (65 Hz)'");
        self.cfg.dbx.enabled = true;
        self.cfg.dbx.preamp_gain_db = 0.0; // Gain neutre 0 dB pour éviter toute saturation/saut de volume
        self.cfg.dbx.highpass_80hz = false;
        self.cfg.dbx.deep_bass_65hz = true;
        self.cfg.dbx.comp_drive = 5.5;
        self.cfg.dbx.comp_density = 6.0;
        self.cfg.dbx.deesser_freq_hz = 5600.0;
        self.cfg.dbx.deesser_amount = 6.5;
        self.cfg.dbx.enhancer_lf_detail = 6.5;
        self.cfg.dbx.enhancer_hf_detail = 2.0;
        self.cfg.dbx.gate_threshold_db = -48.0;
        self.cfg.dbx.gate_ratio = 2.0;
        self.restart_dbx286s_dsp();
        self.status_msg =
            "Préréglage RE20 'Radio Nocturne / Voix de Velours (65 Hz)' appliqué en douceur !".to_string();
    }

    fn apply_re20_broadcast_us_preset(&mut self) {
        println!("[DEBUG] Application du préréglage RE20 'Podcast Broadcast US'");
        self.cfg.dbx.enabled = true;
        self.cfg.dbx.preamp_gain_db = 0.0;
        self.cfg.dbx.highpass_80hz = true;
        self.cfg.dbx.deep_bass_65hz = true;
        self.cfg.dbx.comp_drive = 4.5;
        self.cfg.dbx.comp_density = 5.0;
        self.cfg.dbx.deesser_freq_hz = 6400.0;
        self.cfg.dbx.deesser_amount = 4.5;
        self.cfg.dbx.enhancer_lf_detail = 5.5;
        self.cfg.dbx.enhancer_hf_detail = 4.0;
        self.cfg.dbx.gate_threshold_db = -42.0;
        self.cfg.dbx.gate_ratio = 3.0;
        self.restart_dbx286s_dsp();
        self.status_msg =
            "Préréglage RE20 'Podcast Broadcast US (Grave & Articulé)' appliqué !".to_string();
    }

    fn print_pipewire_diagnostics(&mut self) {
        println!("\n================ DIAGNOSTIC PIPEWIRE ================");
        if let Ok(out) = Command::new("pactl").args(["list", "short", "sinks"]).output() {
            println!("--- SINKS (Sorties) ---\n{}", String::from_utf8_lossy(&out.stdout));
        }
        if let Ok(out) = Command::new("pactl")
            .args(["list", "short", "sources"])
            .output()
        {
            println!(
                "--- SOURCES (Micros) ---\n{}",
                String::from_utf8_lossy(&out.stdout)
            );
        }
        if let Ok(out) = Command::new("pw-link").args(["-l"]).output() {
            let txt = String::from_utf8_lossy(&out.stdout);
            println!("--- LIENS PW-LINK ACTIFS (dbx286s / Carla / rme9652) ---");
            for line in txt.lines() {
                if line.contains("dbx286s")
                    || line.contains("Carla")
                    || line.contains("rme9652")
                    || line.contains("AUX")
                    || line.contains("UR22")
                {
                    println!("{}", line);
                }
            }
        }
        println!("=====================================================\n");
        self.status_msg = "Diagnostic PipeWire & Liens XLR affichés dans le terminal.".to_string();
    }

    fn import_eq_file(&mut self) {
        let path = self.import_path_input.trim();
        let Ok(content) = fs::read_to_string(path) else {
            self.status_msg = format!("Impossible de lire le fichier : {}", path);
            return;
        };

        let (spk_name, band_idx) = {
            let spk = &mut self.cfg.speakers[self.selected_speaker_idx];
            spk.ensure_8_bands();
            let mut count = 0;

            for line in content.lines() {
                let trimmed = line.trim();
                if trimmed.starts_with("Filter") && trimmed.contains("Fc") && count < 8 {
                    let parts: Vec<&str> = trimmed.split_whitespace().collect();
                    for i in 0..parts.len() {
                        if parts[i] == "Fc" && i + 1 < parts.len() {
                            if let Ok(f) = parts[i + 1].parse::<f32>() {
                                spk.bands[count].freq_hz = f.clamp(20.0, 20000.0);
                            }
                        } else if parts[i] == "Gain" && i + 1 < parts.len() {
                            if let Ok(g) = parts[i + 1].parse::<f32>() {
                                spk.bands[count].gain_db = g.clamp(-18.0, 18.0);
                            }
                        } else if parts[i] == "Q" && i + 1 < parts.len() {
                            if let Ok(q) = parts[i + 1].parse::<f32>() {
                                spk.bands[count].q = q.clamp(0.1, 15.0);
                            }
                        }
                    }
                    spk.bands[count].enabled = trimmed.contains("ON");
                    count += 1;
                }
            }
            (spk.name.clone(), count)
        };

        self.save_state();
        if self.cfg.eq_enabled {
            self.restart_output_eq_dsp();
        }
        if band_idx > 0 {
            println!(
                "[DEBUG] Import EQ réussi : {} bandes appliquées sur {}",
                band_idx, spk_name
            );
            self.status_msg = format!(
                "{} bandes d'EQ importées avec succès sur {} !",
                band_idx, spk_name
            );
        } else {
            self.status_msg =
                "Fichier lu (attendu format d'export REW / EQ standard : Filter ON PK Fc...)."
                    .to_string();
        }
    }

    fn user_pipewire_conf_path() -> Option<PathBuf> {
        let home = env::var("HOME").ok()?;
        Some(
            PathBuf::from(home)
                .join(".config/pipewire/pipewire.conf.d/92-rme9652-totalmix.conf"),
        )
    }

    fn is_user_config_installed() -> bool {
        Self::user_pipewire_conf_path().map_or(false, |p| p.exists())
    }

    fn toggle_persistent_user_config(&mut self) {
        let Some(path) = Self::user_pipewire_conf_path() else { return };

        if path.exists() {
            let _ = fs::remove_file(&path);
            self.status_msg =
                "Config persistante supprimée de ~/.config/pipewire/pipewire.conf.d/".to_string();
            println!("[DEBUG] Config persistante ~/.config supprimée.");
        } else {
            if let Some(parent) = path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let rate_num = self.cfg.clock_rate.as_hz();
            let conf = format!(
                r#"context.properties = {{
    default.clock.rate          = {rate_num}
    default.clock.allowed-rates = [ 44100 48000 ]
    default.clock.quantum       = 256
}}

context.modules = [
    {{
        name = libpipewire-module-loopback
        args = {{
            node.description = "RME 9652 Multi-Channel (7.1 / Mirror / DCP)"
            capture.props = {{
                node.name      = "rme9652_71_sink"
                media.class    = "Audio/Sink"
                audio.rate     = {rate_num}
                audio.channels = 8
                audio.position = [ FL FR FC LFE RL RR SL SR ]
            }}
            playback.props = {{
                node.name         = "rme9652_71_playback"
                target.object     = "alsa_output.pci-0000_05_00.0.pro-output-0"
                audio.rate        = {rate_num}
                audio.position    = [ AUX8 AUX9 AUX10 AUX11 AUX12 AUX13 AUX14 AUX15 ]
                stream.dont-remix = true
            }}
        }}
    }}
]
"#,
                rate_num = rate_num
            );
            if fs::write(&path, conf).is_ok() {
                self.status_msg =
                    "Config installée dans ~/.config/pipewire/pipewire.conf.d/".to_string();
                println!("[DEBUG] Config persistante écrite dans {:?}", path);
            }
        }
    }

    fn db_to_rme_gain(db: f32) -> u32 {
        if db <= -60.0 {
            0
        } else {
            let linear = 32768.0 * 10.0_f32.powf(db / 20.0);
            linear.clamp(0.0, 65535.0) as u32
        }
    }

    fn peak_to_norm(peak_raw: u32) -> f32 {
        let val = (peak_raw >> 8) as f32 / 8388607.0;
        if val <= 0.0001 {
            0.0
        } else {
            let db = 20.0 * val.log10();
            ((db + 60.0) / 60.0).clamp(0.0, 1.0)
        }
    }

    fn peak_to_db(peak_raw: u32) -> f32 {
        let val = (peak_raw >> 8) as f32 / 8388607.0;
        if val <= 0.00003 {
            -90.0
        } else {
            20.0 * val.log10()
        }
    }

    fn set_matrix_point_db(&mut self, src: usize, dst: usize, db: f32) {
        if src < 52 && dst < 26 {
            self.matrix_db[src][dst] = db.clamp(-60.0, 6.0);
        }
        let gain = Self::db_to_rme_gain(db);
        self.set_matrix_point(src, dst, gain);
    }

    fn set_matrix_point(&self, src: usize, dst: usize, gain: u32) {
        if self.ctl_handle.is_null() {
            return;
        }
        unsafe {
            let mut id: *mut libc::c_void = ptr::null_mut();
            let mut val: *mut libc::c_void = ptr::null_mut();
            if snd_ctl_elem_id_malloc(&mut id) < 0 || snd_ctl_elem_value_malloc(&mut val) < 0 {
                if !id.is_null() {
                    snd_ctl_elem_id_free(id);
                }
                return;
            }

            let c_name = CString::new("Mixer").unwrap();
            snd_ctl_elem_id_set_interface(id, SND_CTL_ELEM_IFACE_HWDEP);
            snd_ctl_elem_id_set_name(id, c_name.as_ptr());
            snd_ctl_elem_value_set_id(val, id);

            snd_ctl_elem_value_set_integer(val, 0, src as libc::c_long);
            snd_ctl_elem_value_set_integer(val, 1, dst as libc::c_long);
            snd_ctl_elem_value_set_integer(val, 2, gain as libc::c_long);

            if snd_ctl_elem_write(self.ctl_handle, val) < 0 {
                snd_ctl_elem_id_set_numid(id, 5);
                snd_ctl_elem_value_set_id(val, id);
                let _ = snd_ctl_elem_write(self.ctl_handle, val);
            }

            snd_ctl_elem_value_free(val);
            snd_ctl_elem_id_free(id);
        }
    }

    fn write_alsa_enum(&self, control_name: &str, enum_idx: u32) {
        if self.ctl_handle.is_null() {
            return;
        }
        unsafe {
            let mut id: *mut libc::c_void = ptr::null_mut();
            let mut val: *mut libc::c_void = ptr::null_mut();
            if snd_ctl_elem_id_malloc(&mut id) < 0 || snd_ctl_elem_value_malloc(&mut val) < 0 {
                if !id.is_null() {
                    snd_ctl_elem_id_free(id);
                }
                return;
            }

            if let Ok(c_name) = CString::new(control_name) {
                for iface in [
                    SND_CTL_ELEM_IFACE_MIXER,
                    SND_CTL_ELEM_IFACE_PCM,
                    SND_CTL_ELEM_IFACE_HWDEP,
                ] {
                    snd_ctl_elem_id_set_interface(id, iface);
                    snd_ctl_elem_id_set_name(id, c_name.as_ptr());
                    snd_ctl_elem_value_set_id(val, id);
                    snd_ctl_elem_value_set_enumerated(val, 0, enum_idx);
                    if snd_ctl_elem_write(self.ctl_handle, val) >= 0 {
                        println!(
                            "[DEBUG] Contrôle ALSA '{}' positionné sur index {} (iface {})",
                            control_name, enum_idx, iface
                        );
                        break;
                    }
                }
            }

            snd_ctl_elem_value_free(val);
            snd_ctl_elem_id_free(id);
        }
    }

    fn clear_entire_hardware_matrix(&mut self) {
        self.matrix_db = [[-60.0; 26]; 52];
        for dst in 0..26 {
            for src in 0..52 {
                self.set_matrix_point(src, dst, 0);
            }
        }
    }

    fn clear_ada8000_outputs(&mut self) {
        for dst in 8..16 {
            for src in 0..52 {
                self.matrix_db[src][dst] = -60.0;
                self.set_matrix_point(src, dst, 0);
            }
        }
    }

    fn apply_routing_matrix(&mut self, commit_log: bool) {
        self.clear_ada8000_outputs();

        if self.panic_muted {
            self.stop_gaming_spatial_dsp();
            self.status_msg = "🔇 PANIC MUTE ACTIF : Toutes les sorties matérielles sont coupées."
                .to_string();
            if commit_log {
                println!("[DEBUG] PANIC MUTE activé : toutes les sorties FPGA sont à 0.");
            }
            return;
        }

        // Démarre (ou met à jour en temps réel) le moteur spatial 4.0 dès que le Mode Jeu est actif
        self.ensure_gaming_spatial_dsp_running();

        if self.cfg.safe_limit_locked && self.cfg.master_db > -12.0 {
            self.cfg.master_db = -12.0;
        }

        let db_front = self.cfg.master_db + self.cfg.front_trim_db;
        let db_rear = self.cfg.master_db + self.cfg.rear_trim_db;

        match self.cfg.mode {
            RoutingMode::Mono1Xlr => {
                let db_mono = db_front - 3.0;
                self.set_matrix_point_db(PB_9_FL, OUT_ADAT9_AVG, db_mono);
                self.set_matrix_point_db(PB_10_FR, OUT_ADAT9_AVG, db_mono);
                self.set_matrix_point_db(PB_9_FL, OUT_ADAT10_AVD, db_mono);
                self.set_matrix_point_db(PB_10_FR, OUT_ADAT10_AVD, db_mono);

                self.set_matrix_point_db(PB_1_L, OUT_ADAT9_AVG, db_mono);
                self.set_matrix_point_db(PB_2_R, OUT_ADAT9_AVG, db_mono);
                self.status_msg =
                    "Mode MONO (1 prise XLR : L+R sommés sur ADAT 9 / 10) appliqué".to_string();
            }

            RoutingMode::Stereo => {
                self.set_matrix_point_db(PB_1_L, OUT_ADAT9_AVG, db_front);
                self.set_matrix_point_db(PB_2_R, OUT_ADAT10_AVD, db_front);
                self.set_matrix_point_db(PB_9_FL, OUT_ADAT9_AVG, db_front);
                self.set_matrix_point_db(PB_10_FR, OUT_ADAT10_AVD, db_front);
                self.status_msg = "Mode Stéréo 2.0 (2 prises XLR : ADAT 9/10) appliqué".to_string();
            }

            RoutingMode::MirrorQuad => {
                self.set_matrix_point_db(PB_1_L, OUT_ADAT9_AVG, db_front);
                self.set_matrix_point_db(PB_2_R, OUT_ADAT10_AVD, db_front);
                self.set_matrix_point_db(PB_9_FL, OUT_ADAT9_AVG, db_front);
                self.set_matrix_point_db(PB_10_FR, OUT_ADAT10_AVD, db_front);
                self.set_matrix_point_db(PB_9_FL, OUT_ADAT13_ARG, db_rear);
                self.set_matrix_point_db(PB_10_FR, OUT_ADAT14_ARD, db_rear);

                self.set_matrix_point_db(PB_1_L, OUT_ADAT13_ARG, db_rear);
                self.set_matrix_point_db(PB_2_R, OUT_ADAT14_ARD, db_rear);

                self.set_matrix_point_db(PB_13_RL, OUT_ADAT13_ARG, db_rear);
                self.set_matrix_point_db(PB_14_RR, OUT_ADAT14_ARD, db_rear);
                self.status_msg = "Mode Mirror (Quad 4.0) appliqué".to_string();
            }

            RoutingMode::GamingSpatial => {
                // 1. Calcul 100% INDÉPENDANT de l'Avant (db_front) et de l'Arrière (db_rear) :
                //    Baisser le Trim Avant ne baissera PLUS JAMAIS le son à l'arrière !
                let db_dir_rear = (db_rear + self.cfg.gaming_rear_boost_db).clamp(-60.0, 6.0);
                let db_amb_front = (db_front + self.cfg.gaming_ambient_db).clamp(-60.0, 6.0);
                let db_amb_rear = (db_dir_rear + self.cfg.gaming_ambient_db).clamp(-60.0, 6.0);

                // 2. JEUX STÉRÉO / NON-DIRECTIONNELS (ex: Roblox / Sober sur FL & FR) :
                //    Comportement Mirror Quad 4.0 propre (Gauche -> AV-G + AR-G, Droite -> AV-D + AR-D, 0% côté opposé)
                //    Si gaming_ambient_db = 0 dB -> identique au Mirror Quad ; si < 0 dB -> arrière plus doux sur le stéréo
                self.set_matrix_point_db(PB_9_FL, OUT_ADAT9_AVG, db_front);
                self.set_matrix_point_db(PB_10_FR, OUT_ADAT10_AVD, db_front);
                self.set_matrix_point_db(PB_9_FL, OUT_ADAT13_ARG, db_amb_rear);
                self.set_matrix_point_db(PB_10_FR, OUT_ADAT14_ARD, db_amb_rear);

                self.set_matrix_point_db(PB_1_L, OUT_ADAT9_AVG, db_front);
                self.set_matrix_point_db(PB_2_R, OUT_ADAT10_AVD, db_front);
                self.set_matrix_point_db(PB_1_L, OUT_ADAT13_ARG, db_amb_rear);
                self.set_matrix_point_db(PB_2_R, OUT_ADAT14_ARD, db_amb_rear);

                // 3. SONS NON-DIRECTIONNELS 5.1 / 7.1 (Centre FC + Basses LFE) -> PARTOUT PLUS BAS (sur les 4 enceintes)
                self.set_matrix_point_db(PB_11_FC, OUT_ADAT9_AVG, db_amb_front);
                self.set_matrix_point_db(PB_11_FC, OUT_ADAT10_AVD, db_amb_front);
                self.set_matrix_point_db(PB_11_FC, OUT_ADAT13_ARG, db_amb_rear);
                self.set_matrix_point_db(PB_11_FC, OUT_ADAT14_ARD, db_amb_rear);

                let db_lfe_f = (db_amb_front + self.cfg.lfe_mix_db + 3.0).clamp(-60.0, 6.0);
                let db_lfe_r = (db_amb_rear + self.cfg.lfe_mix_db + 3.0).clamp(-60.0, 6.0);
                self.set_matrix_point_db(PB_12_LFE, OUT_ADAT9_AVG, db_lfe_f);
                self.set_matrix_point_db(PB_12_LFE, OUT_ADAT10_AVD, db_lfe_f);
                self.set_matrix_point_db(PB_12_LFE, OUT_ADAT13_ARG, db_lfe_r);
                self.set_matrix_point_db(PB_12_LFE, OUT_ADAT14_ARD, db_lfe_r);

                // 4. SONS DIRECTIONNELS ARRIÈRE & LATÉRAUX 5.1 / 7.1 (RL, RR, SL, SR) :
                //    100% dans le coin arrière concerné (0% à l'Avant, 0% dans le côté opposé)
                self.set_matrix_point_db(PB_13_RL, OUT_ADAT13_ARG, db_dir_rear);
                self.set_matrix_point_db(PB_14_RR, OUT_ADAT14_ARD, db_dir_rear);
                let db_side_r = (db_dir_rear + self.cfg.side_mix_db).clamp(-60.0, 6.0);
                self.set_matrix_point_db(PB_15_SL, OUT_ADAT13_ARG, db_side_r);
                self.set_matrix_point_db(PB_16_SR, OUT_ADAT14_ARD, db_side_r);

                self.status_msg = format!(
                    "🎮 Mode Jeu FPGA 4.0 : Avant={:.1} dB | Arrière={:.1} dB | Non-directionnel={:.1} dB",
                    db_front, db_dir_rear, self.cfg.gaming_ambient_db
                );
            }

            RoutingMode::Surround71 => {
                let db_center = db_front + self.cfg.center_mix_db;
                let db_lfe_front = db_front + self.cfg.lfe_mix_db;
                let db_lfe_rear = db_rear + self.cfg.lfe_mix_db;
                let db_side_rear = db_rear + self.cfg.side_mix_db;
                let db_side_front = db_front + self.cfg.side_mix_db - 4.5;

                self.set_matrix_point_db(PB_9_FL, OUT_ADAT9_AVG, db_front);
                self.set_matrix_point_db(PB_10_FR, OUT_ADAT10_AVD, db_front);
                self.set_matrix_point_db(PB_11_FC, OUT_ADAT9_AVG, db_center);
                self.set_matrix_point_db(PB_11_FC, OUT_ADAT10_AVD, db_center);

                self.set_matrix_point_db(PB_12_LFE, OUT_ADAT9_AVG, db_lfe_front);
                self.set_matrix_point_db(PB_12_LFE, OUT_ADAT10_AVD, db_lfe_front);
                if self.cfg.lfe_to_rear {
                    self.set_matrix_point_db(PB_12_LFE, OUT_ADAT13_ARG, db_lfe_rear);
                    self.set_matrix_point_db(PB_12_LFE, OUT_ADAT14_ARD, db_lfe_rear);
                }

                self.set_matrix_point_db(PB_13_RL, OUT_ADAT13_ARG, db_rear);
                self.set_matrix_point_db(PB_14_RR, OUT_ADAT14_ARD, db_rear);
                self.set_matrix_point_db(PB_15_SL, OUT_ADAT13_ARG, db_side_rear);
                self.set_matrix_point_db(PB_16_SR, OUT_ADAT14_ARD, db_side_rear);
                self.set_matrix_point_db(PB_15_SL, OUT_ADAT9_AVG, db_side_front);
                self.set_matrix_point_db(PB_16_SR, OUT_ADAT10_AVD, db_side_front);

                self.status_msg = "Mode 7.1 Surround -> Downmix 4.0 actif".to_string();
            }

            RoutingMode::Cinema71Dcp => {
                let db_center = db_front + self.cfg.center_mix_db;
                let db_lfe_front = db_front + self.cfg.lfe_mix_db;
                let db_lfe_rear = db_rear + self.cfg.lfe_mix_db;
                let db_ls_rs = db_rear + self.cfg.side_mix_db;

                self.set_matrix_point_db(PB_9_FL, OUT_ADAT9_AVG, db_front);
                self.set_matrix_point_db(PB_10_FR, OUT_ADAT10_AVD, db_front);
                self.set_matrix_point_db(PB_11_FC, OUT_ADAT9_AVG, db_center);
                self.set_matrix_point_db(PB_11_FC, OUT_ADAT10_AVD, db_center);

                self.set_matrix_point_db(PB_12_LFE, OUT_ADAT9_AVG, db_lfe_front);
                self.set_matrix_point_db(PB_12_LFE, OUT_ADAT10_AVD, db_lfe_front);
                if self.cfg.lfe_to_rear {
                    self.set_matrix_point_db(PB_12_LFE, OUT_ADAT13_ARG, db_lfe_rear);
                    self.set_matrix_point_db(PB_12_LFE, OUT_ADAT14_ARD, db_lfe_rear);
                }

                self.set_matrix_point_db(PB_13_RL, OUT_ADAT13_ARG, db_ls_rs);
                self.set_matrix_point_db(PB_14_RR, OUT_ADAT14_ARD, db_ls_rs);

                if !self.cfg.dcp_mute_ch78_hi_vin {
                    self.set_matrix_point_db(PB_15_SL, OUT_ADAT13_ARG, db_rear);
                    self.set_matrix_point_db(PB_16_SR, OUT_ADAT14_ARD, db_rear);
                }

                self.status_msg = "Mode 7.1 DCP Cinéma -> Downmix 4.0 actif".to_string();
            }
        }

        // Retour Monitoring Vocal dédié sur PB_3_MON_L (AUX2) et PB_4_MON_R (AUX3)
        // Contrôlé par son propre fader `monitor_gain_db` (-25 dB par défaut) dans le FPGA !
        if self.cfg.dbx.enabled && self.cfg.dbx.monitor_to_rme_speakers {
            let db_mon = (db_front + self.cfg.dbx.monitor_gain_db).clamp(-60.0, -6.0);
            self.set_matrix_point_db(PB_3_MON_L, OUT_ADAT9_AVG, db_mon);
            self.set_matrix_point_db(PB_4_MON_R, OUT_ADAT10_AVD, db_mon);
        }

        let db_in = self.cfg.master_db + self.cfg.ada_input_gain_db;
        match self.cfg.ada_input_target {
            AdaInputMonitorTarget::Muted => {}
            AdaInputMonitorTarget::ToFront9_10 => {
                for ch in 0..8 {
                    let dst = if ch % 2 == 0 {
                        OUT_ADAT9_AVG
                    } else {
                        OUT_ADAT10_AVD
                    };
                    self.set_matrix_point_db(IN_ADA8000_FIRST + ch, dst, db_in);
                }
            }
            AdaInputMonitorTarget::ToRear13_14 => {
                for ch in 0..8 {
                    let dst = if ch % 2 == 0 {
                        OUT_ADAT13_ARG
                    } else {
                        OUT_ADAT14_ARD
                    };
                    self.set_matrix_point_db(IN_ADA8000_FIRST + ch, dst, db_in);
                }
            }
            AdaInputMonitorTarget::ToQuadFrontRear => {
                for ch in 0..8 {
                    let (dst_f, dst_r) = if ch % 2 == 0 {
                        (OUT_ADAT9_AVG, OUT_ADAT13_ARG)
                    } else {
                        (OUT_ADAT10_AVD, OUT_ADAT14_ARD)
                    };
                    self.set_matrix_point_db(IN_ADA8000_FIRST + ch, dst_f, db_in);
                    self.set_matrix_point_db(IN_ADA8000_FIRST + ch, dst_r, db_in);
                }
            }
            AdaInputMonitorTarget::Direct1To1Adat2 => {
                for ch in 0..8 {
                    self.set_matrix_point_db(IN_ADA8000_FIRST + ch, 8 + ch, db_in);
                }
            }
        }

        if commit_log {
            println!(
                "[DEBUG] Matrice FPGA appliquée -> Mode={:?}, Master={:.1} dB, Avant={:.1} dB, Arrière={:.1} dB, MonitorVoix={:.1} dB",
                self.cfg.mode,
                self.cfg.master_db,
                self.cfg.master_db + self.cfg.front_trim_db,
                self.cfg.master_db + self.cfg.rear_trim_db,
                self.cfg.dbx.monitor_gain_db
            );
            self.save_state();
        }
    }

    fn apply_clock_rate(&mut self, rate: ClockRate, restart_streams: bool) {
        self.cfg.clock_rate = rate;
        let (alsa_enum_idx, pw_rate, rate_num) = match rate {
            ClockRate::Hz44100 => (2, "44100", 44100),
            ClockRate::Hz48000 => (3, "48000", 48000),
        };

        println!(
            "[DEBUG] Synchronisation de l'horloge RME + PipeWire sur {} Hz...",
            pw_rate
        );

        if let Some(mut child) = self.loopback_child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }

        if let Some(rme_sink) = Self::ensure_rme_pro_audio_profile() {
            let _ = Command::new("pactl")
                .args(["suspend-sink", &rme_sink, "1"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }

        self.write_alsa_enum("Sample Clock Source", alsa_enum_idx);

        let _ = Command::new("pw-metadata")
            .args(["-n", "settings", "0", "clock.rate", pw_rate])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = Command::new("pw-metadata")
            .args(["-n", "settings", "0", "clock.force-rate", pw_rate])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();

        if let Some(rme_sink) = Self::ensure_rme_pro_audio_profile() {
            let _ = Command::new("pactl")
                .args(["suspend-sink", &rme_sink, "0"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }

        self.hw_freq_hz = rate_num;
        self.pw_rme_rate_hz = rate_num;
        self.pw_virtual_rate_hz = rate_num;

        if restart_streams {
            self.start_runtime_71_sink();
            if self.cfg.dbx.enabled {
                self.restart_dbx286s_dsp();
            }
            if self.cfg.eq_enabled {
                self.restart_output_eq_dsp();
            }
        }

        self.save_state();
        self.status_msg = format!(
            "Horloge RME Master + Sink 7.1 synchronisés sur {} Hz",
            pw_rate
        );
    }

    fn poll_peaks(&mut self) {
        if let Some(file) = &self.hwdep_file {
            unsafe {
                let _ = libc::ioctl(
                    file.as_raw_fd(),
                    SNDRV_HDSP_IOCTL_GET_PEAK_RMS,
                    &mut self.peaks as *mut HdspPeakRms,
                );
            }
        }
    }

    fn poll_sync_status(&mut self) {
        if let Some(until) = self.sweep_active_until {
            if Instant::now() >= until {
                self.stop_calibration_signal();
            }
        }

        self.poll_autocal_step();

        if self.last_status_poll.elapsed() < Duration::from_millis(800) {
            return;
        }
        self.last_status_poll = Instant::now();

        if let Some(idx) = Self::detect_rme_card() {
            if idx != self.card_index {
                println!(
                    "[DEBUG] Changement d'index ALSA de la RME détecté : card{} -> card{}",
                    self.card_index, idx
                );
                self.card_index = idx;
                let hwdep_path = format!("/dev/snd/hwC{}D0", idx);
                self.hwdep_file = OpenOptions::new().read(true).open(&hwdep_path).ok();
            }
        }

        let proc_path = format!("/proc/asound/card{}/hdsp", self.card_index);
        if let Ok(content) = fs::read_to_string(&proc_path) {
            for line in content.lines() {
                let trimmed = line.trim();
                if let Some(rest) = trimmed.strip_prefix("ADAT2:") {
                    let status = rest.trim();
                    if status.eq_ignore_ascii_case("Sync") {
                        self.adat2_state = AdatState::Sync;
                    } else if status.eq_ignore_ascii_case("Lock") {
                        self.adat2_state = AdatState::Lock;
                    } else {
                        self.adat2_state = AdatState::NoLock;
                    }
                } else if let Some(rest) = trimmed.strip_prefix("System Clock Frequency:") {
                    if let Ok(freq) = rest.trim().parse::<u32>() {
                        self.hw_freq_hz = freq;
                    }
                }
            }
        }

        if let Ok(out) = Command::new("pactl").args(["list", "short", "sinks"]).output() {
            let stdout = String::from_utf8_lossy(&out.stdout);
            for line in stdout.lines() {
                if line.contains("pci-0000_05_00.0") {
                    for token in line.split_whitespace() {
                        if let Some(num_str) = token.strip_suffix("Hz") {
                            if let Ok(rate) = num_str.parse::<u32>() {
                                self.pw_rme_rate_hz = rate;
                            }
                        }
                    }
                } else if line.contains("rme9652_71_sink") {
                    for token in line.split_whitespace() {
                        if let Some(num_str) = token.strip_suffix("Hz") {
                            if let Ok(rate) = num_str.parse::<u32>() {
                                self.pw_virtual_rate_hz = rate;
                            }
                        }
                    }
                }
            }
        }
    }

    fn draw_meter(ui: &mut egui::Ui, label: &str, norm_l: f32, norm_r: f32) {
        ui.vertical(|ui| {
            ui.label(egui::RichText::new(label).strong().size(11.0));
            ui.horizontal(|ui| {
                for val in [norm_l, norm_r] {
                    let (rect, _) =
                        ui.allocate_exact_size(egui::vec2(14.0, 105.0), egui::Sense::hover());
                    ui.painter()
                        .rect_filled(rect, 3.0_f32, egui::Color32::from_rgb(18, 20, 24));

                    let fill_h = rect.height() * val;
                    let fill_rect = egui::Rect::from_min_max(
                        egui::pos2(rect.min.x, rect.max.y - fill_h),
                        rect.max,
                    );
                    let color = if val > 0.92 {
                        egui::Color32::from_rgb(235, 64, 52)
                    } else if val > 0.75 {
                        egui::Color32::from_rgb(245, 190, 40)
                    } else {
                        egui::Color32::from_rgb(50, 205, 95)
                    };
                    ui.painter().rect_filled(fill_rect, 3.0_f32, color);
                }
            });
        });
    }

    fn render_secondary_26x26_window(&mut self, ctx: &egui::Context) {
        if !self.show_full_26x26_window {
            return;
        }

        let viewport_id = egui::ViewportId::from_hash_of("rme9652_full_26x26_window");
        let builder = egui::ViewportBuilder::default()
            .with_title("RME HDSP 9652 — TotalMix 26x26 Complet (Entrées / Playbacks / Sorties)")
            .with_inner_size([1340.0, 820.0]);

        ctx.show_viewport_immediate(viewport_id, builder, |ctx, _class| {
            ctx.set_pixels_per_point(self.cfg.ui_scale);

            if ctx.input(|i| i.viewport().close_requested()) {
                self.show_full_26x26_window = false;
            }

            egui::TopBottomPanel::top("full_26x26_top_bar")
                .frame(
                    egui::Frame::none()
                        .fill(egui::Color32::from_rgb(22, 25, 32))
                        .inner_margin(10.0_f32),
                )
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.heading("🎛 RME 9652 — Console & Matrice Matérielle 26x26");
                        ui.separator();

                        ui.label("Vue :");
                        ui.selectable_value(
                            &mut self.full_win_mode,
                            FullWindowMode::SubmixConsole3Rows,
                            "🎚 Console 3 Rangées (Mode Submix)",
                        );
                        ui.selectable_value(
                            &mut self.full_win_mode,
                            FullWindowMode::MatrixGrid52x26,
                            "🔢 Grille Matrice 52x26",
                        );

                        ui.separator();
                        ui.label("Banque de canaux :");
                        ui.selectable_value(
                            &mut self.full_win_bank,
                            ChannelBankFilter::Adat2Ada8000,
                            "★ ADAT 2 : ADA8000 (9..16)",
                        );
                        ui.selectable_value(
                            &mut self.full_win_bank,
                            ChannelBankFilter::Adat1,
                            "ADAT 1 (1..8)",
                        );
                        ui.selectable_value(
                            &mut self.full_win_bank,
                            ChannelBankFilter::Adat3,
                            "ADAT 3 (17..24)",
                        );
                        ui.selectable_value(
                            &mut self.full_win_bank,
                            ChannelBankFilter::Spdif,
                            "S/PDIF (25..26)",
                        );
                        ui.selectable_value(
                            &mut self.full_win_bank,
                            ChannelBankFilter::All26,
                            "Tout afficher (1..26)",
                        );
                    });
                });

            egui::CentralPanel::default().show(ctx, |ui| {
                let range = self.full_win_bank.range();

                match self.full_win_mode {
                    FullWindowMode::SubmixConsole3Rows => {
                        ui.horizontal(|ui| {
                            ui.colored_label(
                                egui::Color32::from_rgb(120, 210, 255),
                                format!(
                                    "Submix actif : Tu règles ce qui est envoyé vers la sortie physique [ Out {} : {} ] (Clique sur une sortie de la Rangée 3 en bas pour changer de Submix)",
                                    self.selected_submix_output + 1,
                                    Self::channel_short_label(self.selected_submix_output)
                                ),
                            );
                        });
                        ui.add_space(6.0);

                        egui::ScrollArea::both().show(ui, |ui| {
                            let target_out = self.selected_submix_output;

                            // RANGÉE 1 : ENTRÉES MATÉRIELLES
                            Self::styled_card_frame().show(ui, |ui| {
                                ui.label(
                                    egui::RichText::new(
                                        "1. ENTRÉES MATÉRIELLES (HARDWARE INPUTS -> Sortie Submix sélectionnée)",
                                    )
                                    .strong()
                                    .color(egui::Color32::from_rgb(245, 170, 90)),
                                );
                                ui.add_space(6.0);
                                ui.horizontal(|ui| {
                                    for ch in range.clone() {
                                        ui.allocate_ui_with_layout(
                                            egui::vec2(78.0, 175.0),
                                            egui::Layout::top_down(egui::Align::Center),
                                            |ui| {
                                                egui::Frame::group(ui.style())
                                                    .fill(egui::Color32::from_rgb(22, 25, 30))
                                                    .inner_margin(6.0_f32)
                                                    .show(ui, |ui| {
                                                        ui.vertical_centered(|ui| {
                                                            ui.label(
                                                                egui::RichText::new(format!(
                                                                    "In {}\n{}",
                                                                    ch + 1,
                                                                    Self::channel_short_label(ch)
                                                                ))
                                                                .size(10.0)
                                                                .strong(),
                                                            );

                                                            let peak = Self::peak_to_norm(
                                                                self.peaks.input_peaks[ch],
                                                            );
                                                            let mut db =
                                                                self.matrix_db[ch][target_out];

                                                            ui.horizontal(|ui| {
                                                                let (rect, _) = ui
                                                                    .allocate_exact_size(
                                                                        egui::vec2(10.0, 80.0),
                                                                        egui::Sense::hover(),
                                                                    );
                                                                ui.painter().rect_filled(
                                                                    rect,
                                                                    2.0_f32,
                                                                    egui::Color32::from_rgb(
                                                                        14, 16, 20,
                                                                    ),
                                                                );
                                                                let fill = egui::Rect::from_min_max(
                                                                    egui::pos2(
                                                                        rect.min.x,
                                                                        rect.max.y
                                                                            - rect.height() * peak,
                                                                    ),
                                                                    rect.max,
                                                                );
                                                                ui.painter().rect_filled(
                                                                    fill,
                                                                    2.0_f32,
                                                                    egui::Color32::from_rgb(
                                                                        245, 165, 65,
                                                                    ),
                                                                );

                                                                if ui
                                                                    .add(
                                                                        egui::Slider::new(
                                                                            &mut db,
                                                                            -60.0..=6.0,
                                                                        )
                                                                        .vertical()
                                                                        .show_value(false),
                                                                    )
                                                                    .changed()
                                                                {
                                                                    self.set_matrix_point_db(
                                                                        ch, target_out, db,
                                                                    );
                                                                }
                                                            });

                                                            ui.label(
                                                                egui::RichText::new(
                                                                    if db <= -60.0 {
                                                                        "-∞ dB".to_string()
                                                                    } else {
                                                                        format!("{:.1} dB", db)
                                                                    },
                                                                )
                                                                .size(10.0),
                                                            );
                                                            if ui
                                                                .small_button(if db <= -60.0 {
                                                                    "0 dB"
                                                                } else {
                                                                    "Mute"
                                                                })
                                                                .clicked()
                                                            {
                                                                let new_db = if db <= -60.0 {
                                                                    0.0
                                                                } else {
                                                                    -60.0
                                                                };
                                                                self.set_matrix_point_db(
                                                                    ch, target_out, new_db,
                                                                );
                                                            }
                                                        });
                                                    });
                                            },
                                        );
                                    }
                                });
                            });

                            ui.add_space(8.0);

                            // RANGÉE 2 : PLAYBACKS LOGICIELS
                            Self::styled_card_frame().show(ui, |ui| {
                                ui.label(
                                    egui::RichText::new(
                                        "2. FLUX LOGICIELS LINUX / PIPEWIRE (SOFTWARE PLAYBACKS -> Sortie Submix sélectionnée)",
                                    )
                                    .strong()
                                    .color(egui::Color32::from_rgb(110, 200, 255)),
                                );
                                ui.add_space(6.0);
                                ui.horizontal(|ui| {
                                    for ch in range.clone() {
                                        let src_idx = 26 + ch;
                                        ui.allocate_ui_with_layout(
                                            egui::vec2(78.0, 175.0),
                                            egui::Layout::top_down(egui::Align::Center),
                                            |ui| {
                                                egui::Frame::group(ui.style())
                                                    .fill(egui::Color32::from_rgb(22, 25, 30))
                                                    .inner_margin(6.0_f32)
                                                    .show(ui, |ui| {
                                                        ui.vertical_centered(|ui| {
                                                            ui.label(
                                                                egui::RichText::new(format!(
                                                                    "Pb {}\n{}",
                                                                    ch + 1,
                                                                    Self::channel_short_label(ch)
                                                                ))
                                                                .size(10.0)
                                                                .strong(),
                                                            );

                                                            let peak = Self::peak_to_norm(
                                                                self.peaks.playback_peaks[ch],
                                                            );
                                                            let mut db =
                                                                self.matrix_db[src_idx][target_out];

                                                            ui.horizontal(|ui| {
                                                                let (rect, _) = ui
                                                                    .allocate_exact_size(
                                                                        egui::vec2(10.0, 80.0),
                                                                        egui::Sense::hover(),
                                                                    );
                                                                ui.painter().rect_filled(
                                                                    rect,
                                                                    2.0_f32,
                                                                    egui::Color32::from_rgb(
                                                                        14, 16, 20,
                                                                    ),
                                                                );
                                                                let fill = egui::Rect::from_min_max(
                                                                    egui::pos2(
                                                                        rect.min.x,
                                                                        rect.max.y
                                                                            - rect.height() * peak,
                                                                    ),
                                                                    rect.max,
                                                                );
                                                                ui.painter().rect_filled(
                                                                    fill,
                                                                    2.0_f32,
                                                                    egui::Color32::from_rgb(
                                                                        80, 185, 255,
                                                                    ),
                                                                );

                                                                if ui
                                                                    .add(
                                                                        egui::Slider::new(
                                                                            &mut db,
                                                                            -60.0..=6.0,
                                                                        )
                                                                        .vertical()
                                                                        .show_value(false),
                                                                    )
                                                                    .changed()
                                                                {
                                                                    self.set_matrix_point_db(
                                                                        src_idx, target_out, db,
                                                                    );
                                                                }
                                                            });

                                                            ui.label(
                                                                egui::RichText::new(
                                                                    if db <= -60.0 {
                                                                        "-∞ dB".to_string()
                                                                    } else {
                                                                        format!("{:.1} dB", db)
                                                                    },
                                                                )
                                                                .size(10.0),
                                                            );
                                                            if ui
                                                                .small_button(if db <= -60.0 {
                                                                    "-15 dB"
                                                                } else {
                                                                    "Mute"
                                                                })
                                                                .clicked()
                                                            {
                                                                let new_db = if db <= -60.0 {
                                                                    -15.2
                                                                } else {
                                                                    -60.0
                                                                };
                                                                self.set_matrix_point_db(
                                                                    src_idx, target_out, new_db,
                                                                );
                                                            }
                                                        });
                                                    });
                                            },
                                        );
                                    }
                                });
                            });

                            ui.add_space(8.0);

                            // RANGÉE 3 : SORTIES PHYSIQUES
                            Self::styled_card_frame().show(ui, |ui| {
                                ui.label(
                                    egui::RichText::new(
                                        "3. SORTIES PHYSIQUES (HARDWARE OUTPUTS — Clique sur une sortie pour éditer son Submix)",
                                    )
                                    .strong()
                                    .color(egui::Color32::from_rgb(100, 235, 140)),
                                );
                                ui.add_space(6.0);
                                ui.horizontal(|ui| {
                                    for ch in range.clone() {
                                        let is_selected = self.selected_submix_output == ch;
                                        ui.allocate_ui_with_layout(
                                            egui::vec2(78.0, 125.0),
                                            egui::Layout::top_down(egui::Align::Center),
                                            |ui| {
                                                let frame = egui::Frame::group(ui.style())
                                                    .fill(if is_selected {
                                                        egui::Color32::from_rgb(35, 85, 55)
                                                    } else {
                                                        egui::Color32::from_rgb(22, 25, 30)
                                                    })
                                                    .inner_margin(6.0_f32);

                                                frame.show(ui, |ui| {
                                                    ui.vertical_centered(|ui| {
                                                        if ui
                                                            .selectable_label(
                                                                is_selected,
                                                                egui::RichText::new(format!(
                                                                    "Out {}\n{}",
                                                                    ch + 1,
                                                                    Self::channel_short_label(ch)
                                                                ))
                                                                .size(10.0)
                                                                .strong(),
                                                            )
                                                            .clicked()
                                                        {
                                                            self.selected_submix_output = ch;
                                                        }

                                                        let peak = Self::peak_to_norm(
                                                            self.peaks.output_peaks[ch],
                                                        );
                                                        let (rect, _) = ui.allocate_exact_size(
                                                            egui::vec2(14.0, 55.0),
                                                            egui::Sense::hover(),
                                                        );
                                                        ui.painter().rect_filled(
                                                            rect,
                                                            2.0_f32,
                                                            egui::Color32::from_rgb(14, 16, 20),
                                                        );
                                                        let fill = egui::Rect::from_min_max(
                                                            egui::pos2(
                                                                rect.min.x,
                                                                rect.max.y - rect.height() * peak,
                                                            ),
                                                            rect.max,
                                                        );
                                                        ui.painter().rect_filled(
                                                            fill,
                                                            2.0_f32,
                                                            egui::Color32::from_rgb(60, 225, 110),
                                                        );
                                                    });
                                                });
                                            },
                                        );
                                    }
                                });
                            });
                        });
                    }

                    FullWindowMode::MatrixGrid52x26 => {
                        ui.label("Astuce : Glisse la souris sur une case pour régler le gain en dB (-60 dB = Muet), ou double-clique pour saisir une valeur précise.");
                        ui.add_space(6.0);

                        egui::ScrollArea::both().show(ui, |ui| {
                            egui::Grid::new("full_matrix_52x26_grid")
                                .striped(true)
                                .spacing([6.0, 4.0])
                                .show(ui, |ui| {
                                    ui.label(egui::RichText::new("Source \\ Sortie").strong());
                                    for dst in range.clone() {
                                        ui.label(
                                            egui::RichText::new(format!(
                                                "Out {}\n{}",
                                                dst + 1,
                                                Self::channel_short_label(dst)
                                            ))
                                            .strong()
                                            .size(10.5),
                                        );
                                    }
                                    ui.end_row();

                                    for pb_ch in range.clone() {
                                        let src = 26 + pb_ch;
                                        ui.colored_label(
                                            egui::Color32::from_rgb(110, 200, 255),
                                            format!(
                                                "Pb {} ({})",
                                                pb_ch + 1,
                                                Self::channel_short_label(pb_ch)
                                            ),
                                        );
                                        for dst in range.clone() {
                                            let mut db = self.matrix_db[src][dst];
                                            let active = db > -60.0;
                                            let resp = ui.add(
                                                egui::DragValue::new(&mut db)
                                                    .range(-60.0..=6.0)
                                                    .speed(0.2)
                                                    .suffix(if active { " dB" } else { " (M)" }),
                                            );
                                            if resp.changed() {
                                                self.set_matrix_point_db(src, dst, db);
                                            }
                                        }
                                        ui.end_row();
                                    }

                                    for in_ch in range.clone() {
                                        let src = in_ch;
                                        ui.colored_label(
                                            egui::Color32::from_rgb(245, 170, 90),
                                            format!(
                                                "In {} ({})",
                                                in_ch + 1,
                                                Self::channel_short_label(in_ch)
                                            ),
                                        );
                                        for dst in range.clone() {
                                            let mut db = self.matrix_db[src][dst];
                                            let active = db > -60.0;
                                            let resp = ui.add(
                                                egui::DragValue::new(&mut db)
                                                    .range(-60.0..=6.0)
                                                    .speed(0.2)
                                                    .suffix(if active { " dB" } else { " (M)" }),
                                            );
                                            if resp.changed() {
                                                self.set_matrix_point_db(src, dst, db);
                                            }
                                        }
                                        ui.end_row();
                                    }
                                });
                        });
                    }
                }
            });
        });
    }
}

impl Drop for RmeTotalMixApp {
    fn drop(&mut self) {
        println!("[DEBUG] Fermeture de RmeTotalMixApp - arrêt des modules enfants...");
        if let Some(mut child) = self.sweep_child.take() {
            let _ = child.kill();
        }
        if let Some(mut child) = self.eq_dsp_child.take() {
            let _ = child.kill();
        }
        if let Some(mut child) = self.loopback_child.take() {
            let _ = child.kill();
        }
        if let Some(mut child) = self.dbx_child.take() {
            let _ = child.kill();
        }
        self.stop_gaming_spatial_dsp();
        if !self.ctl_handle.is_null() {
            unsafe {
                snd_ctl_close(self.ctl_handle);
            }
        }
    }
}

impl eframe::App for RmeTotalMixApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        ctx.set_pixels_per_point(self.cfg.ui_scale);
        self.poll_peaks();
        self.poll_sync_status();
        ctx.request_repaint_after(Duration::from_millis(33));

        if !ctx.wants_keyboard_input() && ctx.input(|i| i.key_pressed(egui::Key::Space)) {
            self.panic_muted = !self.panic_muted;
            self.apply_routing_matrix(true);
        }

        self.render_secondary_26x26_window(ctx);

        // =========================================================================
        // 1. BANDEAU SUPÉRIEUR MATÉRIEL
        // =========================================================================
        egui::TopBottomPanel::top("top_hardware_bar")
            .frame(
                egui::Frame::none()
                    .fill(egui::Color32::from_rgb(18, 21, 27))
                    .inner_margin(10.0_f32),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.heading(
                        egui::RichText::new("🎛 RME 9652 — TotalMix")
                            .color(egui::Color32::from_rgb(220, 230, 245)),
                    );
                    ui.separator();

                    ui.label("Horloge :");
                    if ui
                        .selectable_label(self.cfg.clock_rate == ClockRate::Hz44100, "44.1 kHz")
                        .clicked()
                    {
                        self.apply_clock_rate(ClockRate::Hz44100, true);
                    }
                    if ui
                        .selectable_label(self.cfg.clock_rate == ClockRate::Hz48000, "48.0 kHz")
                        .clicked()
                    {
                        self.apply_clock_rate(ClockRate::Hz48000, true);
                    }

                    ui.separator();
                    match self.adat2_state {
                        AdatState::Sync => {
                            ui.colored_label(
                                egui::Color32::from_rgb(60, 220, 100),
                                format!("● ADA8000 SYNC ({} Hz)", self.hw_freq_hz),
                            );
                        }
                        AdatState::Lock => {
                            ui.colored_label(
                                egui::Color32::from_rgb(245, 190, 40),
                                "● ADA8000 LOCK",
                            );
                        }
                        AdatState::NoLock => {
                            ui.colored_label(
                                egui::Color32::from_rgb(235, 64, 52),
                                "✖ ADA8000 ÉTEINTE",
                            );
                        }
                        AdatState::Unknown => {
                            ui.label("...");
                        }
                    }

                    ui.separator();
                    ui.label("Zoom UI :");
                    for (scale, label) in [
                        (1.0_f32, "100%"),
                        (1.10_f32, "110%"),
                        (1.20_f32, "120%"),
                        (1.35_f32, "135%"),
                    ] {
                        if ui
                            .selectable_label((self.cfg.ui_scale - scale).abs() < 0.03, label)
                            .clicked()
                        {
                            self.cfg.ui_scale = scale;
                            println!("[DEBUG] Zoom UI réglé sur {}", label);
                            self.save_state();
                        }
                    }

                    ui.separator();
                    let win_btn = egui::Button::new(
                        egui::RichText::new(if self.show_full_26x26_window {
                            "🪟 Fermer TotalMix 26x26"
                        } else {
                            "🪟 Ouvrir TotalMix 26x26 Complet"
                        })
                        .strong(),
                    )
                    .fill(egui::Color32::from_rgb(40, 75, 115));
                    if ui.add(win_btn).clicked() {
                        self.show_full_26x26_window = !self.show_full_26x26_window;
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let mute_btn = egui::Button::new(
                            egui::RichText::new(if self.panic_muted {
                                "🔇 MUTE ACTIF (ESPACE)"
                            } else {
                                "🛑 PANIC MUTE"
                            })
                            .strong()
                            .color(egui::Color32::WHITE),
                        )
                        .fill(if self.panic_muted {
                            egui::Color32::from_rgb(220, 40, 40)
                        } else {
                            egui::Color32::from_rgb(130, 35, 35)
                        });
                        if ui.add(mute_btn).clicked() {
                            self.panic_muted = !self.panic_muted;
                            self.apply_routing_matrix(true);
                        }
                    });
                });

                if self.hw_freq_hz != self.pw_rme_rate_hz
                    || self.hw_freq_hz != self.pw_virtual_rate_hz
                {
                    ui.add_space(6.0);
                    egui::Frame::none()
                        .fill(egui::Color32::from_rgb(115, 55, 10))
                        .rounding(4.0_f32)
                        .inner_margin(8.0_f32)
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.colored_label(
                                    egui::Color32::from_rgb(255, 220, 140),
                                    format!(
                                        "⚠ CONFLIT DE FRÉQUENCE : RME = {} Hz | Sink RME = {} Hz | Sink 7.1 = {} Hz",
                                        self.hw_freq_hz, self.pw_rme_rate_hz, self.pw_virtual_rate_hz
                                    ),
                                );
                                if ui.button("⚡ Aligner tout en 44.1 kHz").clicked() {
                                    self.apply_clock_rate(ClockRate::Hz44100, true);
                                }
                                if ui.button("⚡ Aligner tout en 48.0 kHz").clicked() {
                                    self.apply_clock_rate(ClockRate::Hz48000, true);
                                }
                            });
                        });
                }
            });

        // =========================================================================
        // 2. BARRE DE NAVIGATION & PRESETS
        // =========================================================================
        egui::TopBottomPanel::top("navigation_and_presets_bar")
            .frame(
                egui::Frame::none()
                    .fill(egui::Color32::from_rgb(25, 29, 37))
                    .inner_margin(10.0_f32),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 12.0;

                    for (tab, title, accent) in [
                        (
                            ActiveTab::MixerAndRouting,
                            "🎚  1. SORTIES 7.1 / MIRROR & VOLUMES",
                            egui::Color32::from_rgb(45, 105, 165),
                        ),
                        (
                            ActiveTab::Dbx286sProcessor,
                            "🎙  2. MICRO RE20 : FABFILTER (CARLA) & LADSPA",
                            egui::Color32::from_rgb(145, 75, 35),
                        ),
                        (
                            ActiveTab::SpeakerCalibrationEq,
                            "📐  3. CALIBRATION (DBX RTA-M) & EQ 8 BANDES",
                            egui::Color32::from_rgb(45, 125, 85),
                        ),
                    ] {
                        let is_active = self.active_tab == tab;
                        let btn = egui::Button::new(
                            egui::RichText::new(title)
                                .size(14.0)
                                .strong()
                                .color(if is_active {
                                    egui::Color32::WHITE
                                } else {
                                    egui::Color32::from_rgb(185, 195, 210)
                                }),
                        )
                        .fill(if is_active {
                            accent
                        } else {
                            egui::Color32::from_rgb(36, 41, 50)
                        })
                        .min_size(egui::vec2(265.0, 34.0));

                        if ui.add(btn).clicked() {
                            self.active_tab = tab;
                        }
                    }
                });

                ui.add_space(8.0);

                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("💾 Presets Globaux :").strong());
                    let current_preset_name = self
                        .presets
                        .get(self.selected_preset_idx)
                        .map(|p| p.name.clone())
                        .unwrap_or_else(|| "Aucun".to_string());

                    egui::ComboBox::from_id_salt("preset_combo")
                        .selected_text(current_preset_name)
                        .width(260.0)
                        .show_ui(ui, |ui| {
                            for (idx, preset) in self.presets.iter().enumerate() {
                                ui.selectable_value(
                                    &mut self.selected_preset_idx,
                                    idx,
                                    preset.name.as_str(),
                                );
                            }
                        });

                    if ui.button("📂 Charger").clicked() {
                        if let Some(preset) = self.presets.get(self.selected_preset_idx).cloned() {
                            println!("[DEBUG] Chargement du preset '{}'", preset.name);
                            self.cfg = preset.config;
                            for spk in &mut self.cfg.speakers {
                                spk.ensure_8_bands();
                            }
                            self.apply_clock_rate(self.cfg.clock_rate, true);
                            self.apply_routing_matrix(true);
                            self.status_msg = format!("Preset '{}' chargé !", preset.name);
                        }
                    }

                    ui.separator();
                    ui.label("Nouveau :");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.new_preset_name).desired_width(140.0),
                    );

                    if ui.button("➕ Sauvegarder").clicked() {
                        let name = self.new_preset_name.trim().to_string();
                        if !name.is_empty() {
                            if let Some(existing) = self.presets.iter_mut().find(|p| p.name == name)
                            {
                                existing.config = self.cfg.clone();
                            } else {
                                self.presets.push(NamedPreset {
                                    name: name.clone(),
                                    config: self.cfg.clone(),
                                });
                                self.selected_preset_idx = self.presets.len() - 1;
                            }
                            self.save_presets_to_disk();
                            self.status_msg = format!("Preset '{}' sauvegardé !", name);
                        }
                    }

                    if self.presets.len() > 1
                        && ui
                            .button("🗑")
                            .on_hover_text("Supprimer ce preset")
                            .clicked()
                    {
                        let removed = self.presets.remove(self.selected_preset_idx);
                        if self.selected_preset_idx >= self.presets.len() {
                            self.selected_preset_idx = self.presets.len().saturating_sub(1);
                        }
                        self.save_presets_to_disk();
                        self.status_msg = format!("Preset '{}' supprimé.", removed.name);
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("🔍 Diagnostic PipeWire & Liens XLR").clicked() {
                            self.print_pipewire_diagnostics();
                        }
                    });
                });
            });

        // =========================================================================
        // 3. PIED DE PAGE : BARRE DE STATUT
        // =========================================================================
        egui::TopBottomPanel::bottom("bottom_status_bar")
            .frame(
                egui::Frame::none()
                    .fill(egui::Color32::from_rgb(18, 21, 27))
                    .inner_margin(8.0_f32),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Statut :").strong());
                    ui.colored_label(egui::Color32::from_rgb(150, 210, 255), &self.status_msg);
                });
            });

        // =========================================================================
        // 4. CONTENU CENTRAL DE L'ONGLET ACTIF
        // =========================================================================
        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| match self.active_tab {
                // -----------------------------------------------------------------
                // ONGLET 1 : SORTIES 7.1 / MIRROR & VOLUMES
                // -----------------------------------------------------------------
                ActiveTab::MixerAndRouting => {
                    let mut matrix_live = false;
                    let mut matrix_commit = false;

                    Self::styled_card_frame().show(ui, |ui| {
                        ui.horizontal(|ui| {
                            if ui
                                .button("🔊 Définir RME 9652 comme sortie système par défaut")
                                .clicked()
                            {
                                self.set_as_default_system_sink();
                            }
                            if ui.button("🔔 Test Bruit Rose Sécurisé (-22 dB)").clicked() {
                                self.play_safe_test_tone();
                            }
                            let persistent = Self::is_user_config_installed();
                            let btn_text = if persistent {
                                "★ 7.1 Persistant (~/.config) : ACTIVÉ"
                            } else {
                                "☆ Activer 7.1 Persistant (~/.config)"
                            };
                            if ui.button(btn_text).clicked() {
                                self.toggle_persistent_user_config();
                            }
                        });

                        ui.add_space(8.0);
                        ui.separator();
                        ui.add_space(6.0);

                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("Mode Sorties Enceintes :").strong());
                            matrix_commit |= ui
                                .selectable_value(
                                    &mut self.cfg.mode,
                                    RoutingMode::Mono1Xlr,
                                    "Mono (1 prise XLR)",
                                )
                                .changed();
                            matrix_commit |= ui
                                .selectable_value(
                                    &mut self.cfg.mode,
                                    RoutingMode::Stereo,
                                    "Stéréo (2 prises XLR -> Avant)",
                                )
                                .changed();
                            matrix_commit |= ui
                                .selectable_value(
                                    &mut self.cfg.mode,
                                    RoutingMode::MirrorQuad,
                                    "Mirror (Quad 4.0 -> Avant + Arrière)",
                                )
                                .changed();
                            matrix_commit |= ui
                                .selectable_value(
                                    &mut self.cfg.mode,
                                    RoutingMode::GamingSpatial,
                                    "🎮 Mode Jeu (Directionnel Pur + Ambiant Bas)",
                                )
                                .changed();
                            matrix_commit |= ui
                                .selectable_value(
                                    &mut self.cfg.mode,
                                    RoutingMode::Surround71,
                                    "7.1 Surround -> Downmix 4.0",
                                )
                                .changed();
                            matrix_commit |= ui
                                .selectable_value(
                                    &mut self.cfg.mode,
                                    RoutingMode::Cinema71Dcp,
                                    "7.1 DCP Cinéma -> Downmix 4.0",
                                )
                                .changed();
                        });

                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new("Monitoring Direct ADA8000 (In 9..16) :")
                                    .strong(),
                            );
                            matrix_commit |= ui
                                .selectable_value(
                                    &mut self.cfg.ada_input_target,
                                    AdaInputMonitorTarget::Muted,
                                    "Muet (Aucun retour)",
                                )
                                .changed();
                            matrix_commit |= ui
                                .selectable_value(
                                    &mut self.cfg.ada_input_target,
                                    AdaInputMonitorTarget::ToFront9_10,
                                    "-> Avant (9/10)",
                                )
                                .changed();
                            matrix_commit |= ui
                                .selectable_value(
                                    &mut self.cfg.ada_input_target,
                                    AdaInputMonitorTarget::ToRear13_14,
                                    "-> Arrière (13/14)",
                                )
                                .changed();
                            matrix_commit |= ui
                                .selectable_value(
                                    &mut self.cfg.ada_input_target,
                                    AdaInputMonitorTarget::ToQuadFrontRear,
                                    "-> Avant + Arrière",
                                )
                                .changed();
                            matrix_commit |= ui
                                .selectable_value(
                                    &mut self.cfg.ada_input_target,
                                    AdaInputMonitorTarget::Direct1To1Adat2,
                                    "-> Direct 1:1 (Out 9..16)",
                                )
                                .changed();
                        });
                    });

                    ui.add_space(10.0);

                    Self::styled_card_frame().show(ui, |ui| {
                        ui.label(
                            egui::RichText::new("Volumes Matériels FPGA (24-bit sans latence)")
                                .strong()
                                .size(15.0),
                        );
                        ui.add_space(6.0);

                        let max_master = if self.cfg.safe_limit_locked { -12.0 } else { 6.0 };

                        egui::Grid::new("sliders_grid")
                            .num_columns(2)
                            .spacing([24.0, 8.0])
                            .show(ui, |ui| {
                                ui.label(egui::RichText::new("Master Global (dB) :").strong());
                                ui.horizontal(|ui| {
                                    let r = ui.add(
                                        egui::Slider::new(
                                            &mut self.cfg.master_db,
                                            -60.0..=max_master,
                                        )
                                        .suffix(" dB")
                                        .step_by(0.2),
                                    );
                                    matrix_live |= r.changed();
                                    matrix_commit |= r.drag_stopped() || r.lost_focus();

                                    matrix_commit |= ui
                                        .checkbox(
                                            &mut self.cfg.safe_limit_locked,
                                            "🔒 Bride sécurité (-12 dB max)",
                                        )
                                        .changed();
                                });
                                ui.end_row();

                                ui.label("Trim Avant (ADAT 9/10 — AV-G / AV-D) :");
                                let r = ui.add(
                                    egui::Slider::new(&mut self.cfg.front_trim_db, -24.0..=12.0)
                                        .suffix(" dB")
                                        .step_by(0.2),
                                );
                                matrix_live |= r.changed();
                                matrix_commit |= r.drag_stopped() || r.lost_focus();
                                ui.end_row();

                                ui.label("Trim Arrière (ADAT 13/14 — AR-G / AR-D) :");
                                let r = ui.add(
                                    egui::Slider::new(&mut self.cfg.rear_trim_db, -24.0..=12.0)
                                        .suffix(" dB")
                                        .step_by(0.2),
                                );
                                matrix_live |= r.changed();
                                matrix_commit |= r.drag_stopped() || r.lost_focus();
                                ui.end_row();

                                if self.cfg.ada_input_target != AdaInputMonitorTarget::Muted {
                                    ui.label("Gain Retour Entrées ADA8000 (In 9..16) :");
                                    let r = ui.add(
                                        egui::Slider::new(
                                            &mut self.cfg.ada_input_gain_db,
                                            -36.0..=12.0,
                                        )
                                        .suffix(" dB")
                                        .step_by(0.5),
                                    );
                                    matrix_live |= r.changed();
                                    matrix_commit |= r.drag_stopped() || r.lost_focus();
                                    ui.end_row();
                                }

if self.cfg.mode == RoutingMode::GamingSpatial {
                                    ui.label(
                                        egui::RichText::new(
                                            "🎮 Atténuation Non-Directionnel / Miroir Arrière (0 dB = Miroir 100%) :",
                                        )
                                        .color(egui::Color32::from_rgb(130, 225, 255)),
                                    );
                                    let r = ui.add(
                                        egui::Slider::new(
                                            &mut self.cfg.gaming_ambient_db,
                                            -18.0..=0.0,
                                        )
                                        .suffix(" dB")
                                        .step_by(0.5),
                                    );
                                    matrix_live |= r.changed();
                                    matrix_commit |= r.drag_stopped() || r.lost_focus();
                                    ui.end_row();

                                    ui.label(
                                        egui::RichText::new(
                                            "🎮 Boost Directionnel Arrière (ADAT 13/14) :",
                                        )
                                        .strong()
                                        .color(egui::Color32::from_rgb(110, 245, 150)),
                                    );
                                    let r = ui.add(
                                        egui::Slider::new(
                                            &mut self.cfg.gaming_rear_boost_db,
                                            -6.0..=12.0,
                                        )
                                        .suffix(" dB")
                                        .step_by(0.5),
                                    );
                                    matrix_live |= r.changed();
                                    matrix_commit |= r.drag_stopped() || r.lost_focus();
                                    ui.end_row();
                                }

                                if self.cfg.mode == RoutingMode::Surround71
                                    || self.cfg.mode == RoutingMode::Cinema71Dcp
                                {
                                    ui.label("Downmix Canal Central (Dialogues -> Avant G/D) :");
                                    let r = ui.add(
                                        egui::Slider::new(
                                            &mut self.cfg.center_mix_db,
                                            -18.0..=6.0,
                                        )
                                        .suffix(" dB"),
                                    );
                                    matrix_live |= r.changed();
                                    matrix_commit |= r.drag_stopped() || r.lost_focus();
                                    ui.end_row();

                                    ui.label("Downmix Canal LFE (Basses -> Avant G/D) :");
                                    ui.horizontal(|ui| {
                                        let r = ui.add(
                                            egui::Slider::new(
                                                &mut self.cfg.lfe_mix_db,
                                                -24.0..=6.0,
                                            )
                                            .suffix(" dB"),
                                        );
                                        matrix_live |= r.changed();
                                        matrix_commit |= r.drag_stopped() || r.lost_focus();
                                        matrix_commit |= ui
                                            .checkbox(
                                                &mut self.cfg.lfe_to_rear,
                                                "+ Envoyer aussi à l'Arrière",
                                            )
                                            .changed();
                                    });
                                    ui.end_row();

                                    ui.label("Downmix Surround Latéraux (SL/SR ou Ls/Rs) :");
                                    let r = ui.add(
                                        egui::Slider::new(&mut self.cfg.side_mix_db, -18.0..=6.0)
                                            .suffix(" dB"),
                                    );
                                    matrix_live |= r.changed();
                                    matrix_commit |= r.drag_stopped() || r.lost_focus();
                                    ui.end_row();
                                }

                                if self.cfg.mode == RoutingMode::Cinema71Dcp {
                                    ui.label("Format Pistes DCP 7 & 8 :");
                                    matrix_commit |= ui
                                        .checkbox(
                                            &mut self.cfg.dcp_mute_ch78_hi_vin,
                                            "Couper Ch 7/8 (si HI / VI-N)",
                                        )
                                        .changed();
                                    ui.end_row();
                                }
                            });
                    });

                    if matrix_live || matrix_commit {
                        self.apply_routing_matrix(matrix_commit);
                    }

                    ui.add_space(10.0);

                    Self::styled_card_frame().show(ui, |ui| {
                        ui.label(
                            egui::RichText::new("Vu-mètres Matériels Temps-Réel (ADAT 2 / ADA8000)")
                                .strong()
                                .size(15.0),
                        );
                        ui.add_space(6.0);

                        ui.horizontal(|ui| {
                            ui.group(|ui| {
                                ui.vertical(|ui| {
                                    ui.label("Entrées ADA8000 (In 9..16)");
                                    ui.horizontal(|ui| {
                                        Self::draw_meter(
                                            ui,
                                            "In 9/10",
                                            Self::peak_to_norm(self.peaks.input_peaks[8]),
                                            Self::peak_to_norm(self.peaks.input_peaks[9]),
                                        );
                                        Self::draw_meter(
                                            ui,
                                            "In 11/12",
                                            Self::peak_to_norm(self.peaks.input_peaks[10]),
                                            Self::peak_to_norm(self.peaks.input_peaks[11]),
                                        );
                                        Self::draw_meter(
                                            ui,
                                            "In 13/14",
                                            Self::peak_to_norm(self.peaks.input_peaks[12]),
                                            Self::peak_to_norm(self.peaks.input_peaks[13]),
                                        );
                                        Self::draw_meter(
                                            ui,
                                            "In 15/16",
                                            Self::peak_to_norm(self.peaks.input_peaks[14]),
                                            Self::peak_to_norm(self.peaks.input_peaks[15]),
                                        );
                                    });
                                });
                            });

                            ui.add_space(10.0);

                            ui.group(|ui| {
                                ui.vertical(|ui| {
                                    ui.label("Flux Logiciels 7.1 (PipeWire -> RME)");
                                    ui.horizontal(|ui| {
                                        Self::draw_meter(
                                            ui,
                                            "FL/FR (9/10)",
                                            Self::peak_to_norm(self.peaks.playback_peaks[8]),
                                            Self::peak_to_norm(self.peaks.playback_peaks[9]),
                                        );
                                        Self::draw_meter(
                                            ui,
                                            "C/LFE (11/12)",
                                            Self::peak_to_norm(self.peaks.playback_peaks[10]),
                                            Self::peak_to_norm(self.peaks.playback_peaks[11]),
                                        );
                                        Self::draw_meter(
                                            ui,
                                            "RL/RR (13/14)",
                                            Self::peak_to_norm(self.peaks.playback_peaks[12]),
                                            Self::peak_to_norm(self.peaks.playback_peaks[13]),
                                        );
                                        Self::draw_meter(
                                            ui,
                                            "SL/SR (15/16)",
                                            Self::peak_to_norm(self.peaks.playback_peaks[14]),
                                            Self::peak_to_norm(self.peaks.playback_peaks[15]),
                                        );
                                    });
                                });
                            });

                            ui.add_space(10.0);

                            ui.group(|ui| {
                                ui.vertical(|ui| {
                                    ui.label("Sorties Enceintes ADA8000");
                                    ui.horizontal(|ui| {
                                        Self::draw_meter(
                                            ui,
                                            "AVANT (9/10)",
                                            Self::peak_to_norm(
                                                self.peaks.output_peaks[OUT_ADAT9_AVG],
                                            ),
                                            Self::peak_to_norm(
                                                self.peaks.output_peaks[OUT_ADAT10_AVD],
                                            ),
                                        );
                                        Self::draw_meter(
                                            ui,
                                            "ARRIÈRE (13/14)",
                                            Self::peak_to_norm(
                                                self.peaks.output_peaks[OUT_ADAT13_ARG],
                                            ),
                                            Self::peak_to_norm(
                                                self.peaks.output_peaks[OUT_ADAT14_ARD],
                                            ),
                                        );
                                    });
                                });
                            });
                        });
                    });
                }

                // -----------------------------------------------------------------
                // ONGLET 2 : MICRO RE20 — PONT FABFILTER (CARLA) & VRAIS PLUGINS LADSPA
                // -----------------------------------------------------------------
                ActiveTab::Dbx286sProcessor => {
                    let mut dbx_commit = false;
                    let mut mon_live = false;

                    Self::styled_card_frame().show(ui, |ui| {
                        ui.horizontal(|ui| {
                            dbx_commit |= ui
                                .checkbox(
                                    &mut self.cfg.dbx.enabled,
                                    egui::RichText::new("🟢 Activer le Micro Virtuel & DSP Vocal")
                                        .strong()
                                        .size(15.5),
                                )
                                .changed();

                            ui.separator();
                            if ui
                                .button("🎙 Définir comme Micro Système par défaut (Discord / OBS)")
                                .clicked()
                            {
                                self.set_dbx_as_default_system_mic();
                            }

                            ui.separator();
                            dbx_commit |= ui
                                .checkbox(
                                    &mut self.cfg.dbx.monitor_to_rme_speakers,
                                    "🎧 Écouter ma voix sur la RME",
                                )
                                .changed();

                            if self.cfg.dbx.monitor_to_rme_speakers {
                                let r = ui.add(
                                    egui::Slider::new(
                                        &mut self.cfg.dbx.monitor_gain_db,
                                        -48.0..=-6.0,
                                    )
                                    .text("Volume Retour (dB)"),
                                );
                                mon_live |= r.changed();
                                if r.drag_stopped() || r.lost_focus() {
                                    self.save_state();
                                }
                            }
                        });

                        if mon_live {
                            self.apply_routing_matrix(false);
                        }

                        ui.add_space(8.0);
                        ui.separator();
                        ui.add_space(6.0);

                        // SÉLECTEUR DE VRAI MOTEUR DSP (CARLA FABFILTER vs LADSPA C vs BUILTIN)
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new("Moteur DSP (Plugins Réels) :")
                                    .strong()
                                    .color(egui::Color32::from_rgb(140, 225, 255)),
                            );
                            dbx_commit |= ui
                                .selectable_value(
                                    &mut self.cfg.dbx.backend,
                                    VocalDspBackend::CarlaFabFilterRack,
                                    "🎛 Rack Carla / FabFilter VST3 (Pro-Q3, Pro-C2, Pro-DS, Pro-G via Yabridge)",
                                )
                                .changed();
                            dbx_commit |= ui
                                .selectable_value(
                                    &mut self.cfg.dbx.backend,
                                    VocalDspBackend::LadspaRealPlugins,
                                    "🔌 Vrais Plugins C LADSPA (sc4m_1916 Comp + gate_1410)",
                                )
                                .changed();
                            dbx_commit |= ui
                                .selectable_value(
                                    &mut self.cfg.dbx.backend,
                                    VocalDspBackend::BuiltinBiquadsOnly,
                                    "⚡ Biquads PipeWire (Secours)",
                                )
                                .changed();
                        });

                        if self.cfg.dbx.backend == VocalDspBackend::CarlaFabFilterRack {
                            ui.add_space(6.0);
                            egui::Frame::none()
                                .fill(egui::Color32::from_rgb(35, 50, 72))
                                .rounding(5.0_f32)
                                .inner_margin(10.0_f32)
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        let carla_btn = egui::Button::new(
                                            egui::RichText::new(
                                                "🎛 Lancer / Ouvrir Carla (PipeWire-JACK forcé)",
                                            )
                                            .strong()
                                            .color(egui::Color32::WHITE),
                                        )
                                        .fill(egui::Color32::from_rgb(50, 115, 180));
                                        if ui.add(carla_btn).clicked() {
                                            self.launch_carla_fabfilter_rack();
                                        }

                                        if ui
                                            .button("🔗 Recâbler mes XLR -> Carla (FabFilter) -> Micro Discord")
                                            .clicked()
                                        {
                                            self.cfg.dbx.enabled = true;
                                            self.restart_dbx286s_dsp();
                                        }

                                        ui.separator();
                                        ui.label("Nom nœud PipeWire Carla :");
                                        if ui
                                            .add(
                                                egui::TextEdit::singleline(
                                                    &mut self.cfg.dbx.carla_node_prefix,
                                                )
                                                .desired_width(90.0),
                                            )
                                            .lost_focus()
                                        {
                                            dbx_commit = true;
                                        }
                                    });
                                    ui.add_space(4.0);
                                    ui.colored_label(
                                        egui::Color32::from_rgb(200, 225, 255),
                                        "Chaîne FabFilter RE20 conseillée dans Carla : 1. Pro-G (Gate -48dB) -> 2. Pro-Q 3 (+5.5dB @ 65Hz, -3.5dB dyn @ 245Hz) -> 3. Pro-C 2 (Mode Vocal, Soft Knee) -> 4. Pro-DS (Split-Band 5.2-11kHz) -> 5. Pro-MB (Bande 20-160Hz).",
                                    );
                                });
                        } else if self.cfg.dbx.backend == VocalDspBackend::LadspaRealPlugins {
                            ui.add_space(4.0);
                            if let Some((g_path, c_path)) = Self::detect_ladspa_swh_plugins() {
                                ui.colored_label(
                                    egui::Color32::from_rgb(90, 230, 130),
                                    format!(
                                        "✔ Vrais plugins LADSPA détectés et actifs : {} & {}",
                                        g_path, c_path
                                    ),
                                );
                            } else {
                                ui.colored_label(
                                    egui::Color32::from_rgb(255, 195, 90),
                                    "ℹ Plugins LADSPA swh-plugins non trouvés (fallback biquads actif).",
                                );
                            }
                        }

                        ui.add_space(8.0);
                        ui.separator();
                        ui.add_space(6.0);

                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new("Mode de Sortie & Câblage XLR :").strong(),
                            );
                            dbx_commit |= ui
                                .selectable_value(
                                    &mut self.cfg.dbx.stereo_mode,
                                    DbxStereoMode::MonoDualCentered,
                                    "🎙 MONO — 1 Prise XLR (Centré sur Gauche + Droite)",
                                )
                                .changed();
                            dbx_commit |= ui
                                .selectable_value(
                                    &mut self.cfg.dbx.stereo_mode,
                                    DbxStereoMode::MonoSingleCh,
                                    "🎙 MONO Pur (1 canal MONO strict)",
                                )
                                .changed();
                            dbx_commit |= ui
                                .selectable_value(
                                    &mut self.cfg.dbx.stereo_mode,
                                    DbxStereoMode::StereoTwoXlr,
                                    "🎚 STÉRÉO — 2 Prises XLR (Impair -> Gauche / Pair -> Droite)",
                                )
                                .changed();
                        });

                        ui.add_space(8.0);
                        ui.separator();
                        ui.add_space(6.0);

                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(
                                    "Prises XLR Actives (Cumulables en même temps vers Carla / LADSPA) :",
                                )
                                .strong()
                                .color(egui::Color32::from_rgb(245, 185, 95)),
                            );
                            if ui
                                .button("⚡ Auto-cocher les XLR qui reçoivent du son")
                                .clicked()
                            {
                                self.auto_detect_active_ada8000_xlr();
                            }
                            if ui.button("☑ Cocher les 8 XLR ADA8000").clicked() {
                                self.cfg.dbx.ada8000_xlr_enabled = [true; 8];
                                dbx_commit = true;
                            }
                            if ui.button("☐ Tout décocher ADA8000").clicked() {
                                self.cfg.dbx.ada8000_xlr_enabled = [false; 8];
                                dbx_commit = true;
                            }
                        });

                        ui.add_space(6.0);

                        egui::Grid::new("ada8000_xlr_multi_grid")
                            .num_columns(4)
                            .spacing([18.0, 8.0])
                            .show(ui, |ui| {
                                for ch in 0..8 {
                                    let peak_raw = self.peaks.input_peaks[8 + ch];
                                    let db_val = Self::peak_to_db(peak_raw);
                                    let has_sig = db_val > -52.0;

                                    ui.horizontal(|ui| {
                                        dbx_commit |= ui
                                            .checkbox(
                                                &mut self.cfg.dbx.ada8000_xlr_enabled[ch],
                                                format!(
                                                    "ADA8000 XLR {} (In {} / AUX{})",
                                                    ch + 1,
                                                    ch + 9,
                                                    ch + 8
                                                ),
                                            )
                                            .changed();
                                        ui.colored_label(
                                            if has_sig {
                                                egui::Color32::from_rgb(60, 235, 110)
                                            } else {
                                                egui::Color32::from_rgb(120, 125, 135)
                                            },
                                            if db_val <= -85.0 {
                                                "(-∞)".to_string()
                                            } else {
                                                format!("({:.0} dB)", db_val)
                                            },
                                        );
                                    });

                                    if ch % 4 == 3 {
                                        ui.end_row();
                                    }
                                }
                            });

                        ui.add_space(6.0);

                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("Autres entrées cumulables :").strong());
                            dbx_commit |= ui
                                .checkbox(
                                    &mut self.cfg.dbx.ur22_xlr1_enabled,
                                    "Steinberg UR22mkII — Prise XLR 1 (Gauche)",
                                )
                                .changed();
                            dbx_commit |= ui
                                .checkbox(
                                    &mut self.cfg.dbx.ur22_xlr2_enabled,
                                    "Steinberg UR22mkII — Prise XLR 2 (Droite)",
                                )
                                .changed();
                            ui.separator();
                            ui.checkbox(
                                &mut self.show_adat1_in_dbx,
                                "Afficher ADAT 1 (In 1..8 / AUX0..7)",
                            );
                        });

                        if self.show_adat1_in_dbx {
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                for ch in 0..8 {
                                    dbx_commit |= ui
                                        .checkbox(
                                            &mut self.cfg.dbx.adat1_xlr_enabled[ch],
                                            format!("A1.{} (AUX{})", ch + 1, ch),
                                        )
                                        .changed();
                                }
                            });
                        }
                    });

                    ui.add_space(10.0);

                    // Curseurs LADSPA / Biquads (affichés si on n'est pas en mode Rack Carla Externe)
                    if self.cfg.dbx.backend != VocalDspBackend::CarlaFabFilterRack {
                        Self::styled_card_frame().show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    egui::RichText::new("Préréglages Electro-Voice RE20 (LADSPA sc4m + gate) :")
                                        .strong(),
                                );
                                let btn_velvet = egui::Button::new(
                                    egui::RichText::new(
                                        "🌙 RE20 : Radio Nocturne (Voix de Velours / Graves 65 Hz)",
                                    )
                                    .strong()
                                    .color(egui::Color32::WHITE),
                                )
                                .fill(egui::Color32::from_rgb(95, 55, 135));
                                if ui.add(btn_velvet).clicked() {
                                    self.apply_re20_velvet_night_preset();
                                }

                                let btn_us = egui::Button::new(
                                    egui::RichText::new(
                                        "🎙 RE20 : Podcast Broadcast US (Grave & Articulé)",
                                    )
                                    .strong()
                                    .color(egui::Color32::WHITE),
                                )
                                .fill(egui::Color32::from_rgb(45, 95, 135));
                                if ui.add(btn_us).clicked() {
                                    self.apply_re20_broadcast_us_preset();
                                }
                            });

                            ui.add_space(8.0);
                            ui.separator();
                            ui.add_space(6.0);

                            egui::Grid::new("dbx_grid")
                                .num_columns(2)
                                .spacing([28.0, 14.0])
                                .show(ui, |ui| {
                                    ui.label(
                                        egui::RichText::new("1. PREAMP & COUPE-BAS :").strong(),
                                    );
                                    ui.horizontal(|ui| {
                                        let r = ui.add(
                                            egui::Slider::new(
                                                &mut self.cfg.dbx.preamp_gain_db,
                                                -12.0..=12.0,
                                            )
                                            .text("Gain (dB)"),
                                        );
                                        dbx_commit |= r.drag_stopped() || r.lost_focus();
                                        dbx_commit |= ui
                                            .checkbox(
                                                &mut self.cfg.dbx.highpass_80hz,
                                                "Coupe-bas 80 Hz (décocher pour garder l'infra-grave RE20)",
                                            )
                                            .changed();
                                    });
                                    ui.end_row();

                                    ui.label(
                                        egui::RichText::new("2. COMPRESSOR (LADSPA sc4m_1916) :")
                                            .strong(),
                                    );
                                    ui.horizontal(|ui| {
                                        let r1 = ui.add(
                                            egui::Slider::new(
                                                &mut self.cfg.dbx.comp_drive,
                                                0.0..=10.0,
                                            )
                                            .text("Drive / Seuil"),
                                        );
                                        let r2 = ui.add(
                                            egui::Slider::new(
                                                &mut self.cfg.dbx.comp_density,
                                                0.0..=10.0,
                                            )
                                            .text("Ratio / Density"),
                                        );
                                        dbx_commit |= r1.drag_stopped() || r2.drag_stopped();
                                    });
                                    ui.end_row();

                                    ui.label(
                                        egui::RichText::new("3. DE-ESSER (Adoucissement Sifflantes) :")
                                            .strong(),
                                    );
                                    ui.horizontal(|ui| {
                                        let r1 = ui.add(
                                            egui::Slider::new(
                                                &mut self.cfg.dbx.deesser_freq_hz,
                                                800.0..=10000.0,
                                            )
                                            .text("Fréquence (Hz)"),
                                        );
                                        let r2 = ui.add(
                                            egui::Slider::new(
                                                &mut self.cfg.dbx.deesser_amount,
                                                0.0..=10.0,
                                            )
                                            .text("Reduction"),
                                        );
                                        dbx_commit |= r1.drag_stopped() || r2.drag_stopped();
                                    });
                                    ui.end_row();

                                    ui.label(
                                        egui::RichText::new("4. ENHANCER (Graves Radio & Air) :")
                                            .strong(),
                                    );
                                    ui.horizontal(|ui| {
                                        let r1 = ui.add(
                                            egui::Slider::new(
                                                &mut self.cfg.dbx.enhancer_lf_detail,
                                                0.0..=10.0,
                                            )
                                            .text("LF Detail (+Coffre / -250Hz)"),
                                        );
                                        let r2 = ui.add(
                                            egui::Slider::new(
                                                &mut self.cfg.dbx.enhancer_hf_detail,
                                                0.0..=10.0,
                                            )
                                            .text("HF Detail (Air)"),
                                        );
                                        dbx_commit |= r1.drag_stopped() || r2.drag_stopped();
                                        dbx_commit |= ui
                                            .checkbox(
                                                &mut self.cfg.dbx.deep_bass_65hz,
                                                "🔥 Grave Abyssal 65 Hz (spécial RE20)",
                                            )
                                            .changed();
                                    });
                                    ui.end_row();

                                    ui.label(
                                        egui::RichText::new("5. EXPANDER / GATE (LADSPA gate_1410) :")
                                            .strong(),
                                    );
                                    ui.horizontal(|ui| {
                                        let r1 = ui.add(
                                            egui::Slider::new(
                                                &mut self.cfg.dbx.gate_threshold_db,
                                                -60.0..=-10.0,
                                            )
                                            .text("Threshold (dB)"),
                                        );
                                        let r2 = ui.add(
                                            egui::Slider::new(
                                                &mut self.cfg.dbx.gate_ratio,
                                                1.0..=10.0,
                                            )
                                            .text("Ratio"),
                                        );
                                        dbx_commit |= r1.drag_stopped() || r2.drag_stopped();
                                    });
                                    ui.end_row();
                                });
                        });
                    }

                    if dbx_commit {
                        self.restart_dbx286s_dsp();
                    }
                }

                // -----------------------------------------------------------------
                // ONGLET 3 : MICRO DE MESURE DBX RTA-M, AUTO-CALIBRATION & EQ 8 BANDES
                // -----------------------------------------------------------------
                ActiveTab::SpeakerCalibrationEq => {
                    Self::styled_card_frame().show(ui, |ui| {
                        ui.label(
                            egui::RichText::new(
                                "🎯 1. Micro de Mesure dbx RTA-M & Auto-Calibration Acoustique Multi-Salves",
                            )
                            .strong()
                            .size(15.5)
                            .color(egui::Color32::from_rgb(130, 235, 165)),
                        );
                        ui.add_space(6.0);

                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new("📏 Entrée du Micro de Mesure (dbx RTA-M +48V) :")
                                    .strong()
                                    .color(egui::Color32::from_rgb(245, 195, 95)),
                            );

                            egui::ComboBox::from_id_salt("rta_mic_source_combo")
                                .selected_text(self.cfg.rta_mic_source.label())
                                .width(390.0)
                                .show_ui(ui, |ui| {
                                    ui.label(
                                        egui::RichText::new("Behringer ADA8000 (ADAT 2 : In 9..16)")
                                            .strong(),
                                    );
                                    for ch in 0..8 {
                                        let src = RtaMicInputSource::Ada8000Xlr(ch);
                                        let db = Self::peak_to_db(self.peaks.input_peaks[8 + ch]);
                                        let txt = if db > -85.0 {
                                            format!("{}  [{:.0} dB]", src.label(), db)
                                        } else {
                                            format!("{}  [-∞]", src.label())
                                        };
                                        if ui
                                            .selectable_value(&mut self.cfg.rta_mic_source, src, txt)
                                            .changed()
                                        {
                                            self.save_state();
                                        }
                                    }

                                    ui.separator();
                                    ui.label(
                                        egui::RichText::new("Steinberg UR22mkII (USB)").strong(),
                                    );
                                    if ui
                                        .selectable_value(
                                            &mut self.cfg.rta_mic_source,
                                            RtaMicInputSource::Ur22Input1,
                                            RtaMicInputSource::Ur22Input1.label(),
                                        )
                                        .changed()
                                    {
                                        self.save_state();
                                    }
                                    if ui
                                        .selectable_value(
                                            &mut self.cfg.rta_mic_source,
                                            RtaMicInputSource::Ur22Input2,
                                            RtaMicInputSource::Ur22Input2.label(),
                                        )
                                        .changed()
                                    {
                                        self.save_state();
                                    }

                                    ui.separator();
                                    ui.label(
                                        egui::RichText::new("RME ADAT 1 (In 1..8)").strong(),
                                    );
                                    for ch in 0..8 {
                                        let src = RtaMicInputSource::Adat1Xlr(ch);
                                        if ui
                                            .selectable_value(
                                                &mut self.cfg.rta_mic_source,
                                                src,
                                                src.label(),
                                            )
                                            .changed()
                                        {
                                            self.save_state();
                                        }
                                    }
                                });

                            if ui
                                .button("⚡ Auto-détecter la prise XLR du dbx RTA-M")
                                .clicked()
                            {
                                self.auto_detect_rta_measurement_mic();
                            }

                            match self.cfg.rta_mic_source {
                                RtaMicInputSource::Ada8000Xlr(ch) => {
                                    let db = Self::peak_to_db(self.peaks.input_peaks[8 + ch]);
                                    ui.colored_label(
                                        if db > -50.0 {
                                            egui::Color32::from_rgb(60, 235, 110)
                                        } else {
                                            egui::Color32::from_rgb(160, 165, 175)
                                        },
                                        if db <= -85.0 {
                                            "Niveau RTA-M : -∞ dB".to_string()
                                        } else {
                                            format!("Niveau RTA-M : {:.1} dB", db)
                                        },
                                    );
                                }
                                RtaMicInputSource::Adat1Xlr(ch) => {
                                    let db = Self::peak_to_db(self.peaks.input_peaks[ch]);
                                    ui.colored_label(
                                        egui::Color32::from_rgb(60, 235, 110),
                                        if db <= -85.0 {
                                            "Niveau RTA-M : -∞ dB".to_string()
                                        } else {
                                            format!("Niveau RTA-M : {:.1} dB", db)
                                        },
                                    );
                                }
                                _ => {}
                            }
                        });

                        ui.add_space(4.0);
                        if ui
                            .checkbox(
                                &mut self.cfg.rta_mic_compensation,
                                "📏 Activer la courbe de compensation usine du micro dbx RTA-M (Champ libre 20 Hz – 20 kHz)",
                            )
                            .changed()
                        {
                            self.save_state();
                        }

                        ui.add_space(8.0);

                        ui.horizontal(|ui| {
                            let btn_all4 = egui::Button::new(
                                egui::RichText::new(
                                    "🚀 Lancer Auto-Calibration Complète (4 Enceintes x 3 Salves -> 8 Bandes EQ)",
                                )
                                .strong()
                                .color(egui::Color32::WHITE),
                            )
                            .fill(egui::Color32::from_rgb(35, 130, 75));

                            if ui.add_enabled(!self.autocal.running, btn_all4).clicked() {
                                self.start_multi_burst_auto_calibration(true);
                            }

                            let current_spk_name =
                                self.cfg.speakers[self.selected_speaker_idx].name.clone();
                            if ui
                                .add_enabled(
                                    !self.autocal.running,
                                    egui::Button::new(format!(
                                        "🎯 Calibrer uniquement {} (3 Salves)",
                                        current_spk_name
                                    )),
                                )
                                .clicked()
                            {
                                self.start_multi_burst_auto_calibration(false);
                            }

                            if self.autocal.running
                                && ui
                                    .button(
                                        egui::RichText::new("⏹ Arrêter l'Auto-Calibration")
                                            .strong()
                                            .color(egui::Color32::from_rgb(255, 110, 110)),
                                    )
                                    .clicked()
                            {
                                self.stop_calibration_signal();
                            }
                        });

                        if self.autocal.running {
                            ui.add_space(6.0);
                            let total_steps =
                                (self.autocal.speakers_queue.len() * self.autocal.total_bursts)
                                    .max(1);
                            let done_steps = self.autocal.current_q_idx * self.autocal.total_bursts
                                + self.autocal.current_burst;
                            let progress = (done_steps as f32) / (total_steps as f32);
                            ui.add(
                                egui::ProgressBar::new(progress)
                                    .text(format!(
                                        "Salve {}/{} en cours d'enregistrement sur {}...",
                                        done_steps + 1,
                                        total_steps,
                                        self.cfg.rta_mic_source.label()
                                    ))
                                    .animate(true),
                            );
                        }

                        if !self.autocal.log_report.is_empty() {
                            ui.add_space(6.0);
                            for line in &self.autocal.log_report {
                                ui.colored_label(
                                    egui::Color32::from_rgb(160, 235, 175),
                                    egui::RichText::new(line).size(12.0),
                                );
                            }
                        }
                    });

                    ui.add_space(10.0);

                    Self::styled_card_frame().show(ui, |ui| {
                        ui.label(
                            egui::RichText::new(
                                "🔊 2. Générateur Manuel de Sweep Logarithmique (20 Hz -> 20 000 Hz) & Fréquence Fixe",
                            )
                            .strong()
                            .size(15.0),
                        );
                        ui.add_space(6.0);

                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("Enceinte cible :").strong());
                            ui.selectable_value(
                                &mut self.cal_target,
                                CalibrationTarget::AllActiveSpeakers,
                                "Toutes (4.0)",
                            );
                            ui.selectable_value(
                                &mut self.cal_target,
                                CalibrationTarget::FrontLeftAdat9,
                                "Solo AV-G (ADAT 9)",
                            );
                            ui.selectable_value(
                                &mut self.cal_target,
                                CalibrationTarget::FrontRightAdat10,
                                "Solo AV-D (ADAT 10)",
                            );
                            ui.selectable_value(
                                &mut self.cal_target,
                                CalibrationTarget::RearLeftAdat13,
                                "Solo AR-G (ADAT 13)",
                            );
                            ui.selectable_value(
                                &mut self.cal_target,
                                CalibrationTarget::RearRightAdat14,
                                "Solo AR-D (ADAT 14)",
                            );
                        });

                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::Slider::new(&mut self.cal_duration_sec, 3.0..=15.0)
                                    .text("Durée (s)")
                                    .step_by(1.0),
                            );
                            ui.add(
                                egui::Slider::new(&mut self.cal_level_db, -55.0..=-15.0)
                                    .text("Niveau Signal Sécurisé (dB)"),
                            );
                            ui.add(
                                egui::Slider::new(&mut self.cal_fixed_freq_hz, 20.0..=20000.0)
                                    .logarithmic(true)
                                    .text("Fréq. fixe (Hz)"),
                            );
                        });

                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            if ui
                                .button("▶ Lancer Sweep Manuel Doux (20 Hz -> 20 000 Hz)")
                                .clicked()
                            {
                                self.start_calibration_signal(true);
                            }

                            if ui
                                .button(format!(
                                    "▶ Tester Fréquence Fixe ({:.0} Hz)",
                                    self.cal_fixed_freq_hz
                                ))
                                .clicked()
                            {
                                self.start_calibration_signal(false);
                            }

                            if self.sweep_active_until.is_some()
                                && ui
                                    .button(
                                        egui::RichText::new("⏹ Arrêter le son de test")
                                            .color(egui::Color32::from_rgb(255, 120, 120)),
                                    )
                                    .clicked()
                            {
                                self.stop_calibration_signal();
                            }
                        });
                    });

                    ui.add_space(10.0);

                    Self::styled_card_frame().show(ui, |ui| {
                        let mut eq_commit = false;

                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(
                                    "📐 3. Égalisation Paramétrique 8 Bandes & Export FabFilter Pro-Q 3",
                                )
                                .strong()
                                .size(15.0),
                            );
                            ui.separator();
                            if ui
                                .checkbox(
                                    &mut self.cfg.eq_enabled,
                                    egui::RichText::new("🟢 Activer DSP d'Égalisation 8 Bandes")
                                        .strong(),
                                )
                                .changed()
                            {
                                eq_commit = true;
                            }

                            ui.separator();
                            if ui
                                .button("🔄 Reset EQ à plat (0 dB) sur cette enceinte")
                                .clicked()
                            {
                                self.cfg.speakers[self.selected_speaker_idx].reset_flat();
                                eq_commit = true;
                                self.status_msg = format!(
                                    "EQ 8 bandes remis à plat (0.0 dB) sur {} !",
                                    self.cfg.speakers[self.selected_speaker_idx].name
                                );
                            }

                            if ui
                                .button("🔄 Reset TOUTES les enceintes à plat (4.0)")
                                .clicked()
                            {
                                for spk in &mut self.cfg.speakers {
                                    spk.reset_flat();
                                }
                                self.autocal.log_report.clear();
                                eq_commit = true;
                                self.status_msg =
                                    "Toutes les 4 enceintes ont été remises à plat (8 bandes à 0.0 dB) !"
                                        .to_string();
                            }
                        });
                        ui.add_space(6.0);

                        ui.horizontal(|ui| {
                            for idx in 0..4 {
                                let name = self.cfg.speakers[idx].name.clone();
                                if ui
                                    .selectable_value(&mut self.selected_speaker_idx, idx, name)
                                    .changed()
                                    && self.cfg.eq_enabled
                                {
                                    eq_commit = true;
                                }
                            }
                        });

                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.label("Fichier REW / FabFilter Pro-Q 3 (.txt) :");
                            ui.text_edit_singleline(&mut self.import_path_input);
                            if ui.button("📂 Importer").clicked() {
                                self.import_eq_file();
                            }
                            if ui
                                .button("💾 Exporter ces 8 bandes (.txt Pro-Q 3 / REW)")
                                .clicked()
                            {
                                self.export_eq_for_fabfilter_proq3();
                            }
                        });

                        ui.add_space(6.0);
                        let spk = &mut self.cfg.speakers[self.selected_speaker_idx];
                        spk.ensure_8_bands();

                        ui.horizontal(|ui| {
                            let r = ui.add(
                                egui::Slider::new(&mut spk.delay_ms, 0.0..=50.0)
                                    .text("Délai d'alignement (ms)"),
                            );
                            eq_commit |= r.drag_stopped() || r.lost_focus();
                            eq_commit |= ui
                                .checkbox(&mut spk.invert_phase, "Inverser la phase (180°)")
                                .changed();
                        });

                        ui.add_space(6.0);
                        egui::Grid::new("eq_bands_8_grid")
                            .num_columns(4)
                            .spacing([18.0, 8.0])
                            .show(ui, |ui| {
                                for (i, band) in spk.bands.iter_mut().enumerate() {
                                    eq_commit |= ui
                                        .checkbox(&mut band.enabled, format!("Bande {}", i + 1))
                                        .changed();
                                    let r1 = ui.add(
                                        egui::Slider::new(&mut band.freq_hz, 20.0..=20000.0)
                                            .logarithmic(true)
                                            .suffix(" Hz"),
                                    );
                                    let r2 = ui.add(
                                        egui::Slider::new(&mut band.gain_db, -15.0..=15.0)
                                            .suffix(" dB"),
                                    );
                                    let r3 = ui.add(
                                        egui::Slider::new(&mut band.q, 0.2..=12.0).prefix("Q: "),
                                    );
                                    eq_commit |= r1.drag_stopped()
                                        || r2.drag_stopped()
                                        || r3.drag_stopped();
                                    ui.end_row();
                                }
                            });

                        if eq_commit {
                            self.restart_output_eq_dsp();
                        }
                    });
                }
            });
        });
    }
}

fn main() -> eframe::Result<()> {
    let args: Vec<String> = env::args().collect();
    if args.iter().any(|a| a == "--apply") {
        let _app = RmeTotalMixApp::new(true);
        println!("RME 9652 : Configuration matérielle et horloge appliquées avec succès.");
        return Ok(());
    }

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1280.0, 820.0])
            .with_title("RME 9652 TotalMix Wayland"),
        ..Default::default()
    };
    eframe::run_native(
        "rme9652-totalmix",
        options,
        Box::new(|_cc| Ok(Box::new(RmeTotalMixApp::new(false)))),
    )
}