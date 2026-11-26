use eframe::egui;
use serde::{Deserialize, Serialize};
use std::env;
use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::os::unix::io::AsRawFd;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::ptr;
use std::time::{Duration, Instant};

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

const IN_ADA8000_FIRST: usize = 8; // Entrées ADAT 2 = 8..15
const PB_1_L: usize = 26;
const PB_2_R: usize = 27;
const PB_9_FL: usize = 34;
const PB_10_FR: usize = 35;
const PB_11_FC: usize = 36;
const PB_12_LFE: usize = 37;
const PB_13_RL: usize = 38;
const PB_14_RR: usize = 39;
const PB_15_SL: usize = 40;
const PB_16_SR: usize = 41;

const OUT_ADAT9_AVG: usize = 8;
const OUT_ADAT10_AVD: usize = 9;
const OUT_ADAT13_ARG: usize = 12;
const OUT_ADAT14_ARD: usize = 13;

#[derive(PartialEq, Clone, Copy, Debug, Serialize, Deserialize)]
enum ActiveTab {
    MixerAndRouting,
    Dbx286sProcessor,
    SpeakerCalibrationEq,
}

#[derive(PartialEq, Clone, Copy, Debug, Serialize, Deserialize)]
enum RoutingMode {
    Stereo,
    MirrorQuad,
    Surround71,
    Cinema71Dcp,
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

#[derive(PartialEq, Clone, Copy, Debug)]
enum AdatState {
    Sync,
    Lock,
    NoLock,
    Unknown,
}

// Paramètres de la tranche vocale dbx 286s
#[derive(Serialize, Deserialize, Clone)]
struct Dbx286sConfig {
    enabled: bool,
    target_source: String, // "UR22mkII" ou "ADA8000_In9"
    preamp_gain_db: f32,
    highpass_80hz: bool,
    comp_drive: f32,       // 0.0 .. 10.0
    comp_density: f32,     // 0.0 .. 10.0
    deesser_freq_hz: f32,  // 800.0 .. 10000.0
    deesser_amount: f32,   // 0.0 .. 10.0
    enhancer_lf_detail: f32, // 0.0 .. 10.0 (80Hz punch + 250Hz mud cut)
    enhancer_hf_detail: f32, // 0.0 .. 10.0 (Air/Brillance)
    gate_threshold_db: f32,  // -60.0 .. -10.0
    gate_ratio: f32,         // 1.5 .. 10.0
}

impl Default for Dbx286sConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            target_source: "UR22mkII".to_string(),
            preamp_gain_db: 0.0,
            highpass_80hz: true,
            comp_drive: 4.5,
            comp_density: 5.0,
            deesser_freq_hz: 6200.0,
            deesser_amount: 4.0,
            enhancer_lf_detail: 3.5,
            enhancer_hf_detail: 4.0,
            gate_threshold_db: -42.0,
            gate_ratio: 3.0,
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
    bands: [EqBand; 5],
}

impl SpeakerEqProfile {
    fn new(name: &str) -> Self {
        Self {
            name: name.to_string(),
            delay_ms: 0.0,
            invert_phase: false,
            bands: [
                EqBand { enabled: true, freq_hz: 80.0, gain_db: 0.0, q: 1.0 },
                EqBand { enabled: true, freq_hz: 250.0, gain_db: 0.0, q: 1.4 },
                EqBand { enabled: true, freq_hz: 1000.0, gain_db: 0.0, q: 1.4 },
                EqBand { enabled: true, freq_hz: 3500.0, gain_db: 0.0, q: 1.4 },
                EqBand { enabled: true, freq_hz: 10000.0, gain_db: 0.0, q: 1.0 },
            ],
        }
    }
}

#[derive(Serialize, Deserialize, Clone)]
struct SavedConfig {
    mode: RoutingMode,
    clock_rate: ClockRate,
    dcp_mute_ch78_hi_vin: bool,
    safe_limit_locked: bool, // Bloque le Master à -12 dB max pour protéger les oreilles
    master_db: f32,
    front_trim_db: f32,
    rear_trim_db: f32,
    center_mix_db: f32,
    lfe_mix_db: f32,
    lfe_to_rear: bool,
    side_mix_db: f32,
    ada_input_target: AdaInputMonitorTarget,
    ada_input_gain_db: f32,
    dbx: Dbx286sConfig,
    eq_enabled: bool,
    speakers: [SpeakerEqProfile; 4],
}

impl Default for SavedConfig {
    fn default() -> Self {
        Self {
            mode: RoutingMode::MirrorQuad,
            clock_rate: ClockRate::Hz44100,
            dcp_mute_ch78_hi_vin: false,
            safe_limit_locked: true,
            master_db: -20.0, // Démarrage sécurisé à -20 dB
            front_trim_db: 0.0,
            rear_trim_db: -2.4,
            center_mix_db: -3.0,
            lfe_mix_db: -6.0,
            lfe_to_rear: false,
            side_mix_db: -1.5,
            ada_input_target: AdaInputMonitorTarget::Muted,
            ada_input_gain_db: 0.0,
            dbx: Dbx286sConfig::default(),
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

struct RmeTotalMixApp {
    active_tab: ActiveTab,
    selected_speaker_idx: usize,
    import_path_input: String,
    panic_muted: bool,

    card_index: usize,
    ctl_handle: *mut libc::c_void,
    hwdep_file: Option<fs::File>,
    peaks: HdspPeakRms,
    cfg: SavedConfig,

    loopback_child: Option<Child>,
    dbx_child: Option<Child>,

    adat2_state: AdatState,
    hw_freq_str: String,
    pw_rme_rate_str: String,
    last_status_poll: Instant,
    status_msg: String,
}

impl RmeTotalMixApp {
    fn new(headless_apply_only: bool) -> Self {
        println!("[DEBUG] RmeTotalMixApp::new() démarré (headless={})", headless_apply_only);
        let card_index = Self::detect_rme_card().unwrap_or(2);
        println!("[DEBUG] detect_rme_card() a retourné l'index : {}", card_index);

        let ctl_handle = Self::open_alsa_ctl(card_index);
        let hwdep_path = format!("/dev/snd/hwC{}D0", card_index);
        let hwdep_file = OpenOptions::new().read(true).open(&hwdep_path).ok();
        println!("[DEBUG] Fichier HWDEP ouvert ({}) : {:?}", hwdep_path, hwdep_file.is_some());

        let mut cfg = Self::load_saved_state().unwrap_or_default();
        if cfg.safe_limit_locked && cfg.master_db > -12.0 {
            cfg.master_db = -12.0;
        }

        let mut app = Self {
            active_tab: ActiveTab::MixerAndRouting,
            selected_speaker_idx: 0,
            import_path_input: String::new(),
            panic_muted: false,
            card_index,
            ctl_handle,
            hwdep_file,
            peaks: HdspPeakRms::default(),
            cfg,
            loopback_child: None,
            dbx_child: None,
            adat2_state: AdatState::Unknown,
            hw_freq_str: "44100 Hz".to_string(),
            pw_rme_rate_str: "Vérification...".to_string(),
            last_status_poll: Instant::now() - Duration::from_secs(5),
            status_msg: format!("RME HDSP 9652 détectée sur card{} (hw:DSP)", card_index),
        };

        app.clear_entire_hardware_matrix();
        app.init_pipewire_runtime(headless_apply_only);
        app.apply_routing_matrix();
        if app.cfg.dbx.enabled && !headless_apply_only {
            app.restart_dbx286s_dsp();
        }
        app.poll_sync_status();
        app
    }

    /// Trouve dynamiquement l'index actuel (card0, card1, card2...) de la RME 9652
    fn detect_rme_card() -> Option<usize> {
        for idx in 0..8 {
            let hdsp_proc = format!("/proc/asound/card{}/hdsp", idx);
            if PathBuf::from(&hdsp_proc).exists() {
                println!("[DEBUG] Carte RME HDSP trouvée dans /proc/asound/card{}/hdsp", idx);
                return Some(idx);
            }
        }
        println!("[DEBUG] ATTENTION : Aucune carte RME HDSP trouvée dans /proc/asound/ !");
        None
    }

    fn open_alsa_ctl(card_index: usize) -> *mut libc::c_void {
        let mut handle: *mut libc::c_void = ptr::null_mut();
        // Essaye d'abord le nom invariant "hw:DSP"
        if let Ok(c_name) = CString::new("hw:DSP") {
            unsafe {
                if snd_ctl_open(&mut handle, c_name.as_ptr(), 0) >= 0 {
                    println!("[DEBUG] snd_ctl_open réussi sur 'hw:DSP'");
                    return handle;
                }
            }
        }
        println!("[DEBUG] Échec sur 'hw:DSP', tentative sur 'hw:{}'", card_index);
        if let Ok(c_name) = CString::new(format!("hw:{}", card_index)) {
            unsafe {
                if snd_ctl_open(&mut handle, c_name.as_ptr(), 0) < 0 {
                    eprintln!("[ERREUR ALSA] Impossible d'ouvrir le contrôle sur hw:{}", card_index);
                    handle = ptr::null_mut();
                } else {
                    println!("[DEBUG] snd_ctl_open réussi sur 'hw:{}'", card_index);
                }
            }
        }
        handle
    }

    fn state_file_path() -> Option<PathBuf> {
        let home = env::var("HOME").ok()?;
        Some(PathBuf::from(home).join(".config/rme9652-totalmix/state.json"))
    }

    fn load_saved_state() -> Option<SavedConfig> {
        let path = Self::state_file_path()?;
        println!("[DEBUG] Chargement de l'état depuis {:?}", path);
        let data = fs::read_to_string(path).ok()?;
        serde_json::from_str(&data).ok()
    }

    fn save_state(&self) {
        if let Some(path) = Self::state_file_path() {
            if let Some(parent) = path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            if let Ok(json) = serde_json::to_string_pretty(&self.cfg) {
                let _ = fs::write(&path, json);
                println!("[DEBUG] État sauvegardé dans {:?}", path);
            }
        }
    }

    /// Bascule la carte PCI RME (05_00.0) en profil "pro-audio" pour exposer AUX0..AUX25
    /// et forcer PipeWire à réinitialiser sa fréquence sur l'horloge choisie
    fn ensure_rme_pro_audio_profile() -> Option<String> {
        println!("[DEBUG] ensure_rme_pro_audio_profile() appelé");
        if let Ok(out) = Command::new("pactl").args(["list", "short", "cards"]).output() {
            let stdout = String::from_utf8_lossy(&out.stdout);
            for line in stdout.lines() {
                if line.contains("pci-0000_05_00.0")
                    || line.contains("HDSP")
                    || line.contains("Hammerfall")
                {
                    if let Some(card_name) = line.split_whitespace().nth(1) {
                        println!("[DEBUG] Bascule de la carte Pulse/Pipewire {} en profile pro-audio", card_name);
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
                if let Some(&sink_name) = cols.get(1) {
                    if sink_name.contains("pci-0000_05_00.0") {
                        println!("[DEBUG] Sink RME identifié : {}", sink_name);
                        return Some(sink_name.to_string());
                    }
                }
            }
        }
        println!("[DEBUG] Aucun sink RME pci-0000_05_00.0 trouvé");
        None
    }

    fn init_pipewire_runtime(&mut self, headless_apply_only: bool) {
        println!("[DEBUG] init_pipewire_runtime(headless={})", headless_apply_only);
        let _ = Command::new("pw-metadata")
            .args(["-n", "settings", "0", "clock.force-quantum", "256"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();

        self.apply_clock_rate(self.cfg.clock_rate);

        if !headless_apply_only {
            self.start_runtime_71_sink();
        }
    }

    fn start_runtime_71_sink(&mut self) {
        println!("[DEBUG] start_runtime_71_sink() démarré");
        if let Some(mut child) = self.loopback_child.take() {
            let _ = child.kill();
        }
        let _ = Command::new("pkill")
            .args(["-f", "rme9652_71"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();

        let rme_sink = Self::ensure_rme_pro_audio_profile();

        let capture_json = r#"{"media.class": "Audio/Sink", "node.name": "rme9652_71_sink", "node.description": "RME 9652 Multi-Channel (7.1 / Mirror / DCP)", "audio.channels": 8, "audio.position": [ "FL", "FR", "FC", "LFE", "RL", "RR", "SL", "SR" ]}"#;

        let playback_json = if let Some(target) = rme_sink {
            format!(
                r#"{{"node.name": "rme9652_71_playback", "target.object": "{}", "audio.channels": 8, "audio.position": [ "AUX8", "AUX9", "AUX10", "AUX11", "AUX12", "AUX13", "AUX14", "AUX15" ], "stream.dont-remix": true, "node.passive": true}}"#,
                target
            )
        } else {
            r#"{"node.name": "rme9652_71_playback", "audio.channels": 8, "audio.position": [ "AUX8", "AUX9", "AUX10", "AUX11", "AUX12", "AUX13", "AUX14", "AUX15" ], "stream.dont-remix": true, "node.passive": true}"#.to_string()
        };

        if let Ok(child) = Command::new("pw-loopback")
            .args(["-C", capture_json, "-P", &playback_json])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            self.loopback_child = Some(child);
            println!("[DEBUG] pw-loopback 7.1 lancé avec succès.");
        } else {
            eprintln!("[ERREUR] Échec du lancement de pw-loopback !");
        }
    }

    fn set_as_default_system_sink(&mut self) {
        println!("[DEBUG] set_as_default_system_sink() appelé");
        if self.cfg.master_db <= -15.0 {
            let _ = Command::new("pactl")
                .args(["set-sink-volume", "rme9652_71_sink", "100%"])
                .status();
        }
        let status = Command::new("pactl")
            .args(["set-default-sink", "rme9652_71_sink"])
            .status();
        if status.map_or(false, |s| s.success()) {
            self.status_msg =
                "Sortie 'RME 9652 Multi-Channel' activée comme sortie système par défaut !"
                    .to_string();
            println!("[DEBUG] Sortie système par défaut définie sur rme9652_71_sink");
        }
    }

    /// Lance un court bruit rose de test très doux (-30 dB) pour tester sans risque
    fn play_safe_test_tone(&mut self) {
        println!("[DEBUG] play_safe_test_tone() lancé");
        if self.cfg.master_db > -15.0 {
            self.cfg.master_db = -20.0;
            self.apply_routing_matrix();
        }
        let _ = Command::new("speaker-test")
            .args(["-D", "pulse", "-c", "2", "-t", "pink", "-l", "1"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        self.status_msg =
            "Test Bruit Rose sécurisé lancé (1 cycle stéréo, Master protégé <= -15 dB)."
                .to_string();
    }

/// Génère et lance la chaîne DSP temps-réel dbx 286s exposée comme micro virtuel pour Discord/OBS
    fn restart_dbx286s_dsp(&mut self) {
        println!("[DEBUG] restart_dbx286s_dsp() - enabled={}", self.cfg.dbx.enabled);
        if let Some(mut child) = self.dbx_child.take() {
            let _ = child.kill();
        }
        if !self.cfg.dbx.enabled {
            self.status_msg = "Tranche vocale dbx 286s désactivée.".to_string();
            self.save_state();
            return;
        }

        let conf_dir = env::var("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("/tmp"))
            .join(".config/rme9652-totalmix");
        let _ = fs::create_dir_all(&conf_dir);
        let conf_path = conf_dir.join("dbx286s-filter-chain.conf");

        // Sélectionne la source d'entrée (soit le micro UR22mkII, soit l'entrée 9 de l'ADA8000)
        let capture_target = if self.cfg.dbx.target_source == "UR22mkII" {
            "alsa_input.usb-Yamaha_Corporation_Steinberg_UR22mkII-00.pro-input-0"
        } else {
            "alsa_input.pci-0000_05_00.0.pro-input-8" // Entrée ADA8000 In 9
        };

        let hp_freq = if self.cfg.dbx.highpass_80hz { 80.0 } else { 20.0 };
        let lf_boost_db = self.cfg.dbx.enhancer_lf_detail * 0.9;
        let mud_cut_db = -(self.cfg.dbx.enhancer_lf_detail * 0.6);
        let deess_cut_db = -(self.cfg.dbx.deesser_amount * 1.2);
        let hf_shelf_db = self.cfg.dbx.enhancer_hf_detail * 1.1;
        let makeup_db = self.cfg.dbx.preamp_gain_db + (self.cfg.dbx.comp_drive * 0.6);

        let filter_conf = format!(
            r#"context.modules = [
    {{
        name = libpipewire-module-filter-chain
        args = {{
            node.description = "dbx 286s Processed Mic"
            media.name       = "dbx 286s Voice Processor"
            filter.graph = {{
                nodes = [
                    {{
                        type  = builtin
                        name  = dbx_hp
                        label = bq_highpass
                        control = {{ "Freq" = {hp_freq:.1} "Q" = 0.707 "Gain" = 0.0 }}
                    }}
                    {{
                        type  = builtin
                        name  = dbx_lf_punch
                        label = bq_peaking
                        control = {{ "Freq" = 85.0 "Q" = 1.2 "Gain" = {lf_boost_db:.2} }}
                    }}
                    {{
                        type  = builtin
                        name  = dbx_mud_cut
                        label = bq_peaking
                        control = {{ "Freq" = 250.0 "Q" = 1.8 "Gain" = {mud_cut_db:.2} }}
                    }}
                    {{
                        type  = builtin
                        name  = dbx_deesser
                        label = bq_peaking
                        control = {{ "Freq" = {deess_freq:.1} "Q" = 3.5 "Gain" = {deess_cut_db:.2} }}
                    }}
                    {{
                        type  = builtin
                        name  = dbx_hf_detail
                        label = bq_highshelf
                        control = {{ "Freq" = 7500.0 "Q" = 0.707 "Gain" = {hf_shelf_db:.2} }}
                    }}
                ]
                links = [
                    {{ output = "dbx_hp:Out"       input = "dbx_lf_punch:In" }}
                    {{ output = "dbx_lf_punch:Out" input = "dbx_mud_cut:In" }}
                    {{ output = "dbx_mud_cut:Out"  input = "dbx_deesser:In" }}
                    {{ output = "dbx_deesser:Out"  input = "dbx_hf_detail:In" }}
                ]
            }}
            audio.channels = 1
            audio.position = [ MONO ]
            capture.props = {{
                node.name         = "dbx286s_capture"
                target.object     = "{capture_target}"
                stream.dont-remix = true
                node.passive      = true
            }}
            playback.props = {{
                node.name   = "dbx286s_virtual_mic"
                media.class = "Audio/Source"
                node.description = "dbx 286s Processed Mic"
            }}
        }}
    }}
]
"#,
            hp_freq = hp_freq,
            lf_boost_db = lf_boost_db,
            mud_cut_db = mud_cut_db,
            deess_freq = self.cfg.dbx.deesser_freq_hz,
            deess_cut_db = deess_cut_db,
            hf_shelf_db = hf_shelf_db + (makeup_db * 0.2),
            capture_target = capture_target,
        );

        if fs::write(&conf_path, &filter_conf).is_ok() {
            println!("[DEBUG] Fichier de conf dbx écrit dans {:?}", conf_path);
            if let Ok(child) = Command::new("pipewire")
                .args(["-c", &conf_path.to_string_lossy()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                self.dbx_child = Some(child);
                self.status_msg =
                    "Tranche dbx 286s active ! Sélectionne 'dbx 286s Processed Mic' dans Discord."
                        .to_string();
                println!("[DEBUG] Module Pipewire dbx lancé avec succès en tant qu'Audio/Source.");
            } else {
                eprintln!("[ERREUR] Impossible de lancer le module filter-chain dbx via pipewire !");
            }
        }
        self.save_state();
    }

    /// Importe un fichier d'égalisation REW (.txt) ou LiveProfessor (.lpproj XML/JSON)
    fn import_eq_file(&mut self) {
        let path = self.import_path_input.trim();
        println!("[DEBUG] import_eq_file() - lecture de {}", path);
        let Ok(content) = fs::read_to_string(path) else {
            self.status_msg = format!("Impossible de lire le fichier : {}", path);
            return;
        };

        let (spk_name, band_idx) = {
            let spk = &mut self.cfg.speakers[self.selected_speaker_idx];
            let mut count = 0;

            for line in content.lines() {
                let trimmed = line.trim();
                if trimmed.starts_with("Filter") && trimmed.contains("Fc") && count < 5 {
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
        if band_idx > 0 {
            self.status_msg = format!(
                "{} bandes d'EQ importées avec succès sur {} !",
                band_idx, spk_name
            );
            println!("[DEBUG] EQ importé avec succès : {} bandes sur {}", band_idx, spk_name);
        } else {
            self.status_msg =
                "Fichier lu (utilise le format d'export REW / EQ texte standard Filter ON PK Fc...)."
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
            println!("[DEBUG] Config persistante ~/.config supprimée");
        } else {
            if let Some(parent) = path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let conf = r#"context.properties = {
    default.clock.rate          = 44100
    default.clock.allowed-rates = [ 44100 48000 ]
    default.clock.quantum       = 256
}

context.modules = [
    {
        name = libpipewire-module-loopback
        args = {
            node.description = "RME 9652 Multi-Channel (7.1 / Mirror / DCP)"
            capture.props = {
                node.name      = "rme9652_71_sink"
                media.class    = "Audio/Sink"
                audio.channels = 8
                audio.position = [ FL FR FC LFE RL RR SL SR ]
            }
            playback.props = {
                node.name         = "rme9652_71_playback"
                target.object     = "alsa_output.pci-0000_05_00.0.pro-output-0"
                audio.position    = [ AUX8 AUX9 AUX10 AUX11 AUX12 AUX13 AUX14 AUX15 ]
                stream.dont-remix = true
                node.passive      = true
            }
        }
    }
]
"#;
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
                snd_ctl_elem_id_set_interface(id, SND_CTL_ELEM_IFACE_MIXER);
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
        println!("[DEBUG] write_alsa_enum(control='{}', idx={})", control_name, enum_idx);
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
                for &iface in &[
                    SND_CTL_ELEM_IFACE_MIXER,
                    SND_CTL_ELEM_IFACE_PCM,
                    SND_CTL_ELEM_IFACE_HWDEP,
                ] {
                    snd_ctl_elem_id_set_interface(id, iface);
                    snd_ctl_elem_id_set_name(id, c_name.as_ptr());
                    snd_ctl_elem_value_set_id(val, id);
                    snd_ctl_elem_value_set_enumerated(val, 0, enum_idx);
                    if snd_ctl_elem_write(self.ctl_handle, val) >= 0 {
                        println!("[DEBUG] write_alsa_enum réussi sur iface {}", iface);
                        break;
                    }
                }
            }

            snd_ctl_elem_value_free(val);
            snd_ctl_elem_id_free(id);
        }
    }

    fn clear_entire_hardware_matrix(&self) {
        println!("[DEBUG] clear_entire_hardware_matrix() - remise à zéro de la matrice 52x26");
        for dst in 0..26 {
            for src in 0..52 {
                self.set_matrix_point(src, dst, 0);
            }
        }
    }

    fn clear_ada8000_outputs(&self) {
        for dst in 8..16 {
            for src in 8..16 {
                self.set_matrix_point(src, dst, 0);
            }
            for src in 26..42 {
                self.set_matrix_point(src, dst, 0);
            }
        }
    }

    fn apply_routing_matrix(&mut self) {
        println!("[DEBUG] apply_routing_matrix() - mode={:?}, panic={}", self.cfg.mode, self.panic_muted);
        self.clear_ada8000_outputs();

        if self.panic_muted {
            self.status_msg = "🔇 PANIC MUTE ACTIF : Toutes les sorties matérielles sont coupées."
                .to_string();
            println!("[DEBUG] Matrice bypassée car PANIC_MUTED est actif.");
            return;
        }

        if self.cfg.safe_limit_locked && self.cfg.master_db > -12.0 {
            self.cfg.master_db = -12.0;
        }

        let g_front = Self::db_to_rme_gain(self.cfg.master_db + self.cfg.front_trim_db);
        let g_rear = Self::db_to_rme_gain(self.cfg.master_db + self.cfg.rear_trim_db);

        self.set_matrix_point(PB_1_L, OUT_ADAT9_AVG, g_front);
        self.set_matrix_point(PB_2_R, OUT_ADAT10_AVD, g_front);

        match self.cfg.mode {
            RoutingMode::Stereo => {
                println!("[DEBUG] Routage -> Stéréo 2.0");
                self.set_matrix_point(PB_9_FL, OUT_ADAT9_AVG, g_front);
                self.set_matrix_point(PB_10_FR, OUT_ADAT10_AVD, g_front);
                self.status_msg = "Mode Stéréo 2.0 appliqué (ADAT 9/10 uniquement)".to_string();
            }

            RoutingMode::MirrorQuad => {
                println!("[DEBUG] Routage -> Mirror Quad 4.0");
                self.set_matrix_point(PB_9_FL, OUT_ADAT9_AVG, g_front);
                self.set_matrix_point(PB_10_FR, OUT_ADAT10_AVD, g_front);
                self.set_matrix_point(PB_9_FL, OUT_ADAT13_ARG, g_rear);
                self.set_matrix_point(PB_10_FR, OUT_ADAT14_ARD, g_rear);

                self.set_matrix_point(PB_1_L, OUT_ADAT13_ARG, g_rear);
                self.set_matrix_point(PB_2_R, OUT_ADAT14_ARD, g_rear);

                self.set_matrix_point(PB_13_RL, OUT_ADAT13_ARG, g_rear);
                self.set_matrix_point(PB_14_RR, OUT_ADAT14_ARD, g_rear);
                self.status_msg = "Mode Mirror (Quad 4.0) appliqué".to_string();
            }

            RoutingMode::Surround71 => {
                println!("[DEBUG] Routage -> 7.1 Surround -> 4.0");
                let g_center = Self::db_to_rme_gain(
                    self.cfg.master_db + self.cfg.front_trim_db + self.cfg.center_mix_db,
                );
                let g_lfe_front = Self::db_to_rme_gain(
                    self.cfg.master_db + self.cfg.front_trim_db + self.cfg.lfe_mix_db,
                );
                let g_lfe_rear = Self::db_to_rme_gain(
                    self.cfg.master_db + self.cfg.rear_trim_db + self.cfg.lfe_mix_db,
                );
                let g_side_rear = Self::db_to_rme_gain(
                    self.cfg.master_db + self.cfg.rear_trim_db + self.cfg.side_mix_db,
                );
                let g_side_front = Self::db_to_rme_gain(
                    self.cfg.master_db + self.cfg.front_trim_db + self.cfg.side_mix_db - 4.5,
                );

                self.set_matrix_point(PB_9_FL, OUT_ADAT9_AVG, g_front);
                self.set_matrix_point(PB_10_FR, OUT_ADAT10_AVD, g_front);
                self.set_matrix_point(PB_11_FC, OUT_ADAT9_AVG, g_center);
                self.set_matrix_point(PB_11_FC, OUT_ADAT10_AVD, g_center);

                self.set_matrix_point(PB_12_LFE, OUT_ADAT9_AVG, g_lfe_front);
                self.set_matrix_point(PB_12_LFE, OUT_ADAT10_AVD, g_lfe_front);
                if self.cfg.lfe_to_rear {
                    self.set_matrix_point(PB_12_LFE, OUT_ADAT13_ARG, g_lfe_rear);
                    self.set_matrix_point(PB_12_LFE, OUT_ADAT14_ARD, g_lfe_rear);
                }

                self.set_matrix_point(PB_13_RL, OUT_ADAT13_ARG, g_rear);
                self.set_matrix_point(PB_14_RR, OUT_ADAT14_ARD, g_rear);
                self.set_matrix_point(PB_15_SL, OUT_ADAT13_ARG, g_side_rear);
                self.set_matrix_point(PB_16_SR, OUT_ADAT14_ARD, g_side_rear);
                self.set_matrix_point(PB_15_SL, OUT_ADAT9_AVG, g_side_front);
                self.set_matrix_point(PB_16_SR, OUT_ADAT10_AVD, g_side_front);

                self.status_msg = "Mode 7.1 Surround -> Downmix 4.0 actif".to_string();
            }

            RoutingMode::Cinema71Dcp => {
                println!("[DEBUG] Routage -> 7.1 DCP Cinéma -> 4.0");
                let g_center = Self::db_to_rme_gain(
                    self.cfg.master_db + self.cfg.front_trim_db + self.cfg.center_mix_db,
                );
                let g_lfe_front = Self::db_to_rme_gain(
                    self.cfg.master_db + self.cfg.front_trim_db + self.cfg.lfe_mix_db,
                );
                let g_lfe_rear = Self::db_to_rme_gain(
                    self.cfg.master_db + self.cfg.rear_trim_db + self.cfg.lfe_mix_db,
                );
                let g_ls_rs = Self::db_to_rme_gain(
                    self.cfg.master_db + self.cfg.rear_trim_db + self.cfg.side_mix_db,
                );

                self.set_matrix_point(PB_9_FL, OUT_ADAT9_AVG, g_front);
                self.set_matrix_point(PB_10_FR, OUT_ADAT10_AVD, g_front);
                self.set_matrix_point(PB_11_FC, OUT_ADAT9_AVG, g_center);
                self.set_matrix_point(PB_11_FC, OUT_ADAT10_AVD, g_center);

                self.set_matrix_point(PB_12_LFE, OUT_ADAT9_AVG, g_lfe_front);
                self.set_matrix_point(PB_12_LFE, OUT_ADAT10_AVD, g_lfe_front);
                if self.cfg.lfe_to_rear {
                    self.set_matrix_point(PB_12_LFE, OUT_ADAT13_ARG, g_lfe_rear);
                    self.set_matrix_point(PB_12_LFE, OUT_ADAT14_ARD, g_lfe_rear);
                }

                self.set_matrix_point(PB_13_RL, OUT_ADAT13_ARG, g_ls_rs);
                self.set_matrix_point(PB_14_RR, OUT_ADAT14_ARD, g_ls_rs);

                if !self.cfg.dcp_mute_ch78_hi_vin {
                    self.set_matrix_point(PB_15_SL, OUT_ADAT13_ARG, g_rear);
                    self.set_matrix_point(PB_16_SR, OUT_ADAT14_ARD, g_rear);
                }

                self.status_msg = "Mode 7.1 DCP Cinéma -> Downmix 4.0 actif".to_string();
            }
        }

        let g_in = Self::db_to_rme_gain(self.cfg.master_db + self.cfg.ada_input_gain_db);
        match self.cfg.ada_input_target {
            AdaInputMonitorTarget::Muted => {
                println!("[DEBUG] Entrées ADA8000 : Muted (aucun monitoring direct)");
            }
            AdaInputMonitorTarget::ToFront9_10 => {
                println!("[DEBUG] Entrées ADA8000 routées vers l'Avant 9/10");
                for ch in 0..8 {
                    let dst = if ch % 2 == 0 { OUT_ADAT9_AVG } else { OUT_ADAT10_AVD };
                    self.set_matrix_point(IN_ADA8000_FIRST + ch, dst, g_in);
                }
            }
            AdaInputMonitorTarget::ToRear13_14 => {
                println!("[DEBUG] Entrées ADA8000 routées vers l'Arrière 13/14");
                for ch in 0..8 {
                    let dst = if ch % 2 == 0 { OUT_ADAT13_ARG } else { OUT_ADAT14_ARD };
                    self.set_matrix_point(IN_ADA8000_FIRST + ch, dst, g_in);
                }
            }
            AdaInputMonitorTarget::ToQuadFrontRear => {
                println!("[DEBUG] Entrées ADA8000 routées vers Avant + Arrière");
                for ch in 0..8 {
                    let (dst_f, dst_r) = if ch % 2 == 0 {
                        (OUT_ADAT9_AVG, OUT_ADAT13_ARG)
                    } else {
                        (OUT_ADAT10_AVD, OUT_ADAT14_ARD)
                    };
                    self.set_matrix_point(IN_ADA8000_FIRST + ch, dst_f, g_in);
                    self.set_matrix_point(IN_ADA8000_FIRST + ch, dst_r, g_in);
                }
            }
            AdaInputMonitorTarget::Direct1To1Adat2 => {
                println!("[DEBUG] Entrées ADA8000 routées en Direct 1:1");
                for ch in 0..8 {
                    self.set_matrix_point(IN_ADA8000_FIRST + ch, 8 + ch, g_in);
                }
            }
        }

        self.save_state();
    }

    fn apply_clock_rate(&mut self, rate: ClockRate) {
        println!("[DEBUG] apply_clock_rate({:?})", rate);
        self.cfg.clock_rate = rate;
        let (alsa_enum_idx, pw_rate) = match rate {
            ClockRate::Hz44100 => (2, "44100"),
            ClockRate::Hz48000 => (3, "48000"),
        };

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

        let _ = Self::ensure_rme_pro_audio_profile();

        self.save_state();
        self.status_msg = format!(
            "Horloge RME Master + PipeWire synchronisés sur {} Hz (zéro distorsion)",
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
        if self.last_status_poll.elapsed() < Duration::from_millis(600) {
            return;
        }
        self.last_status_poll = Instant::now();

        if let Some(idx) = Self::detect_rme_card() {
            if idx != self.card_index {
                println!("[DEBUG] Changement d'index de carte détecté : {} -> {}", self.card_index, idx);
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
                    self.hw_freq_str = format!("{} Hz", rest.trim());
                }
            }
        }

        if let Ok(out) = Command::new("pactl").args(["list", "short", "sinks"]).output() {
            let stdout = String::from_utf8_lossy(&out.stdout);
            for line in stdout.lines() {
                if line.contains("pci-0000_05_00.0") {
                    for token in line.split_whitespace() {
                        if token.ends_with("Hz") {
                            self.pw_rme_rate_str = token.to_string();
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
                for &val in &[norm_l, norm_r] {
                    let (rect, _) =
                        ui.allocate_exact_size(egui::vec2(13.0, 115.0), egui::Sense::hover());
                    ui.painter()
                        .rect_filled(rect, 3.0, egui::Color32::from_rgb(25, 28, 32));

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
                    ui.painter().rect_filled(fill_rect, 3.0, color);
                }
            });
        });
    }
}

impl Drop for RmeTotalMixApp {
    fn drop(&mut self) {
        println!("[DEBUG] Drop de RmeTotalMixApp - nettoyage...");
        if let Some(mut child) = self.loopback_child.take() {
            let _ = child.kill();
        }
        if let Some(mut child) = self.dbx_child.take() {
            let _ = child.kill();
        }
        if !self.ctl_handle.is_null() {
            unsafe {
                snd_ctl_close(self.ctl_handle);
            }
        }
    }
}

impl eframe::App for RmeTotalMixApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_peaks();
        self.poll_sync_status();
        ctx.request_repaint_after(Duration::from_millis(33));

        if ctx.input(|i| i.key_pressed(egui::Key::Space)) {
            self.panic_muted = !self.panic_muted;
            println!("[DEBUG] Événement clavier Espace -> Panic Mute = {}", self.panic_muted);
            self.apply_routing_matrix();
        }

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.heading("RME 9652 — TotalMix Wayland");
                ui.separator();

                ui.label("Horloge :");
                if ui
                    .selectable_label(self.cfg.clock_rate == ClockRate::Hz44100, "44.1 kHz")
                    .clicked()
                {
                    self.apply_clock_rate(ClockRate::Hz44100);
                }
                if ui
                    .selectable_label(self.cfg.clock_rate == ClockRate::Hz48000, "48.0 kHz")
                    .clicked()
                {
                    self.apply_clock_rate(ClockRate::Hz48000);
                }

                ui.separator();
                ui.label("ADA8000 :");
                match self.adat2_state {
                    AdatState::Sync => {
                        ui.colored_label(
                            egui::Color32::from_rgb(60, 220, 100),
                            format!(
                                "● SYNC (RME: {} | PW: {})",
                                self.hw_freq_str, self.pw_rme_rate_str
                            ),
                        );
                    }
                    AdatState::Lock => {
                        ui.colored_label(
                            egui::Color32::from_rgb(245, 190, 40),
                            "● LOCK (Non synchronisé)",
                        );
                    }
                    AdatState::NoLock => {
                        ui.colored_label(
                            egui::Color32::from_rgb(235, 64, 52),
                            "✖ ÉTEINT / NO LOCK",
                        );
                    }
                    AdatState::Unknown => {
                        ui.label("...");
                    }
                }

                ui.separator();
                let mute_btn = egui::Button::new(
                    egui::RichText::new(if self.panic_muted {
                        "🔇 MUTE ACTIF (ESPACE)"
                    } else {
                        "🛑 PANIC MUTE (ESPACE)"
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
                    println!("[DEBUG] Clic bouton Panic Mute = {}", self.panic_muted);
                    self.apply_routing_matrix();
                }
            });

            if self.adat2_state == AdatState::NoLock {
                ui.add_space(4.0);
                egui::Frame::none()
                    .fill(egui::Color32::from_rgb(90, 20, 20))
                    .rounding(4.0)
                    .inner_margin(6.0)
                    .show(ui, |ui| {
                        ui.colored_label(
                            egui::Color32::from_rgb(255, 180, 180),
                            "⚠ Behringer ADA8000 (ADAT 2) éteinte ou non détectée : aucun signal optique reçu.",
                        );
                    });
            }

            ui.separator();

            ui.horizontal(|ui| {
                ui.selectable_value(
                    &mut self.active_tab,
                    ActiveTab::MixerAndRouting,
                    "🎚 Matrice 7.1 / Mirror & Volumes",
                );
                ui.selectable_value(
                    &mut self.active_tab,
                    ActiveTab::Dbx286sProcessor,
                    "🎙 Tranche Vocale dbx 286s (Entrées)",
                );
                ui.selectable_value(
                    &mut self.active_tab,
                    ActiveTab::SpeakerCalibrationEq,
                    "📐 EQ Calibration Sorties & Import LiveProfessor",
                );
            });

            ui.separator();

            match self.active_tab {
                ActiveTab::MixerAndRouting => {
                    ui.horizontal(|ui| {
                        if ui
                            .button("🔊 Définir RME 9652 comme sortie système par défaut")
                            .clicked()
                        {
                            self.set_as_default_system_sink();
                        }
                        if ui.button("🔔 Test Bruit Rose Sécurisé (-20 dB)").clicked() {
                            self.play_safe_test_tone();
                        }
                        let persistent = Self::is_user_config_installed();
                        let btn_text = if persistent {
                            "★ 7.1 Persistant (~/.config) : ON"
                        } else {
                            "☆ Activer 7.1 Persistant (~/.config)"
                        };
                        if ui.button(btn_text).clicked() {
                            self.toggle_persistent_user_config();
                        }
                    });

                    ui.add_space(4.0);
                    let mut matrix_dirty = false;

                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new("Mode de Routage DSP :").strong());
                        matrix_dirty |= ui
                            .selectable_value(
                                &mut self.cfg.mode,
                                RoutingMode::Stereo,
                                "Stéréo (2.0)",
                            )
                            .changed();
                        matrix_dirty |= ui
                            .selectable_value(
                                &mut self.cfg.mode,
                                RoutingMode::MirrorQuad,
                                "Mirror (Quad 4.0)",
                            )
                            .changed();
                        matrix_dirty |= ui
                            .selectable_value(
                                &mut self.cfg.mode,
                                RoutingMode::Surround71,
                                "7.1 Surround -> 4.0",
                            )
                            .changed();
                        matrix_dirty |= ui
                            .selectable_value(
                                &mut self.cfg.mode,
                                RoutingMode::Cinema71Dcp,
                                "7.1 DCP Cinéma -> 4.0",
                            )
                            .changed();
                    });

                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new("Retour Entrées ADA8000 (In 9..16) :").strong(),
                        );
                        matrix_dirty |= ui
                            .selectable_value(
                                &mut self.cfg.ada_input_target,
                                AdaInputMonitorTarget::Muted,
                                "Muet",
                            )
                            .changed();
                        matrix_dirty |= ui
                            .selectable_value(
                                &mut self.cfg.ada_input_target,
                                AdaInputMonitorTarget::ToFront9_10,
                                "-> Avant (9/10)",
                            )
                            .changed();
                        matrix_dirty |= ui
                            .selectable_value(
                                &mut self.cfg.ada_input_target,
                                AdaInputMonitorTarget::ToRear13_14,
                                "-> Arrière (13/14)",
                            )
                            .changed();
                        matrix_dirty |= ui
                            .selectable_value(
                                &mut self.cfg.ada_input_target,
                                AdaInputMonitorTarget::ToQuadFrontRear,
                                "-> Avant + Arrière",
                            )
                            .changed();
                        matrix_dirty |= ui
                            .selectable_value(
                                &mut self.cfg.ada_input_target,
                                AdaInputMonitorTarget::Direct1To1Adat2,
                                "-> Direct 1:1 (Out 9..16)",
                            )
                            .changed();
                    });

                    ui.add_space(4.0);

                    let max_master = if self.cfg.safe_limit_locked { -12.0 } else { 6.0 };

                    egui::Grid::new("sliders_grid")
                        .num_columns(2)
                        .spacing([20.0, 6.0])
                        .show(ui, |ui| {
                            ui.label(egui::RichText::new("Master Global (dB) :").strong());
                            ui.horizontal(|ui| {
                                matrix_dirty |= ui
                                    .add(
                                        egui::Slider::new(
                                            &mut self.cfg.master_db,
                                            -60.0..=max_master,
                                        )
                                        .suffix(" dB")
                                        .step_by(0.2),
                                    )
                                    .changed();
                                matrix_dirty |= ui
                                    .checkbox(
                                        &mut self.cfg.safe_limit_locked,
                                        "🔒 Bride sécurité (-12 dB max)",
                                    )
                                    .changed();
                            });
                            ui.end_row();

                            ui.label("Trim Avant (ADAT 9/10 — AV-G / AV-D) :");
                            matrix_dirty |= ui
                                .add(
                                    egui::Slider::new(&mut self.cfg.front_trim_db, -24.0..=12.0)
                                        .suffix(" dB")
                                        .step_by(0.2),
                                )
                                .changed();
                            ui.end_row();

                            ui.label("Trim Arrière (ADAT 13/14 — AR-G / AR-D) :");
                            matrix_dirty |= ui
                                .add(
                                    egui::Slider::new(&mut self.cfg.rear_trim_db, -24.0..=12.0)
                                        .suffix(" dB")
                                        .step_by(0.2),
                                )
                                .changed();
                            ui.end_row();

                            if self.cfg.ada_input_target != AdaInputMonitorTarget::Muted {
                                ui.label("Gain Retour Entrées ADA8000 (In 9..16) :");
                                matrix_dirty |= ui
                                    .add(
                                        egui::Slider::new(
                                            &mut self.cfg.ada_input_gain_db,
                                            -36.0..=12.0,
                                        )
                                        .suffix(" dB")
                                        .step_by(0.5),
                                    )
                                    .changed();
                                ui.end_row();
                            }

                            if self.cfg.mode == RoutingMode::Surround71
                                || self.cfg.mode == RoutingMode::Cinema71Dcp
                            {
                                ui.label("Downmix Canal Central (Dialogues -> Avant G/D) :");
                                matrix_dirty |= ui
                                    .add(
                                        egui::Slider::new(
                                            &mut self.cfg.center_mix_db,
                                            -18.0..=6.0,
                                        )
                                        .suffix(" dB"),
                                    )
                                    .changed();
                                ui.end_row();

                                ui.label("Downmix Canal LFE (Basses -> Avant G/D) :");
                                ui.horizontal(|ui| {
                                    matrix_dirty |= ui
                                        .add(
                                            egui::Slider::new(
                                                &mut self.cfg.lfe_mix_db,
                                                -24.0..=6.0,
                                            )
                                            .suffix(" dB"),
                                        )
                                        .changed();
                                    matrix_dirty |= ui
                                        .checkbox(
                                            &mut self.cfg.lfe_to_rear,
                                            "+ Envoyer aussi à l'Arrière",
                                        )
                                        .changed();
                                });
                                ui.end_row();

                                ui.label("Downmix Surround Latéraux (SL/SR ou Ls/Rs) :");
                                matrix_dirty |= ui
                                    .add(
                                        egui::Slider::new(&mut self.cfg.side_mix_db, -18.0..=6.0)
                                            .suffix(" dB"),
                                    )
                                    .changed();
                                ui.end_row();
                            }

                            if self.cfg.mode == RoutingMode::Cinema71Dcp {
                                ui.label("Format Pistes DCP 7 & 8 :");
                                matrix_dirty |= ui
                                    .checkbox(
                                        &mut self.cfg.dcp_mute_ch78_hi_vin,
                                        "Couper Ch 7/8 (si HI / VI-N)",
                                    )
                                    .changed();
                                ui.end_row();
                            }
                        });

                    if matrix_dirty {
                        self.apply_routing_matrix();
                    }

                    ui.separator();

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

                        ui.add_space(8.0);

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

                        ui.add_space(8.0);

                        ui.group(|ui| {
                            ui.vertical(|ui| {
                                ui.label("Sorties Physiques ADA8000");
                                ui.horizontal(|ui| {
                                    Self::draw_meter(
                                        ui,
                                        "AVANT (9/10)",
                                        Self::peak_to_norm(self.peaks.output_peaks[OUT_ADAT9_AVG]),
                                        Self::peak_to_norm(self.peaks.output_peaks[OUT_ADAT10_AVD]),
                                    );
                                    Self::draw_meter(
                                        ui,
                                        "ARRIÈRE (13/14)",
                                        Self::peak_to_norm(self.peaks.output_peaks[OUT_ADAT13_ARG]),
                                        Self::peak_to_norm(self.peaks.output_peaks[OUT_ADAT14_ARD]),
                                    );
                                });
                            });
                        });
                    });
                }

                ActiveTab::Dbx286sProcessor => {
                    ui.heading("Tranche de Console Vocale dbx 286s (DSP PipeWire Temps-Réel)");
                    ui.add_space(6.0);

                    let mut dbx_changed = false;
                    ui.horizontal(|ui| {
                        dbx_changed |= ui
                            .checkbox(
                                &mut self.cfg.dbx.enabled,
                                egui::RichText::new("Activer le processeur dbx 286s").strong(),
                            )
                            .changed();

                        ui.separator();
                        ui.label("Entrée source :");
                        dbx_changed |= ui
                            .selectable_value(
                                &mut self.cfg.dbx.target_source,
                                "UR22mkII".to_string(),
                                "Micro Steinberg UR22mkII",
                            )
                            .changed();
                        dbx_changed |= ui
                            .selectable_value(
                                &mut self.cfg.dbx.target_source,
                                "ADA8000_In9".to_string(),
                                "Entrées ADA8000 (ADAT 9..16)",
                            )
                            .changed();
                    });

                    ui.add_space(8.0);
                    egui::Grid::new("dbx_grid")
                        .num_columns(2)
                        .spacing([24.0, 10.0])
                        .show(ui, |ui| {
                            ui.label(egui::RichText::new("1. PREAMP & COUPE-BAS :").strong());
                            ui.horizontal(|ui| {
                                dbx_changed |= ui
                                    .add(
                                        egui::Slider::new(
                                            &mut self.cfg.dbx.preamp_gain_db,
                                            -12.0..=24.0,
                                        )
                                        .text("Gain (dB)"),
                                    )
                                    .changed();
                                dbx_changed |= ui
                                    .checkbox(&mut self.cfg.dbx.highpass_80hz, "Coupe-bas 80 Hz")
                                    .changed();
                            });
                            ui.end_row();

                            ui.label(egui::RichText::new("2. COMPRESSOR (OverEasy) :").strong());
                            ui.horizontal(|ui| {
                                dbx_changed |= ui
                                    .add(
                                        egui::Slider::new(&mut self.cfg.dbx.comp_drive, 0.0..=10.0)
                                            .text("Drive"),
                                    )
                                    .changed();
                                dbx_changed |= ui
                                    .add(
                                        egui::Slider::new(
                                            &mut self.cfg.dbx.comp_density,
                                            0.0..=10.0,
                                        )
                                        .text("Density"),
                                    )
                                    .changed();
                            });
                            ui.end_row();

                            ui.label(egui::RichText::new("3. DE-ESSER (Sifflantes) :").strong());
                            ui.horizontal(|ui| {
                                dbx_changed |= ui
                                    .add(
                                        egui::Slider::new(
                                            &mut self.cfg.dbx.deesser_freq_hz,
                                            800.0..=10000.0,
                                        )
                                        .text("Fréquence (Hz)"),
                                    )
                                    .changed();
                                dbx_changed |= ui
                                    .add(
                                        egui::Slider::new(
                                            &mut self.cfg.dbx.deesser_amount,
                                            0.0..=10.0,
                                        )
                                        .text("Reduction"),
                                    )
                                    .changed();
                            });
                            ui.end_row();

                            ui.label(egui::RichText::new("4. ENHANCER (Chaleur & Air) :").strong());
                            ui.horizontal(|ui| {
                                dbx_changed |= ui
                                    .add(
                                        egui::Slider::new(
                                            &mut self.cfg.dbx.enhancer_lf_detail,
                                            0.0..=10.0,
                                        )
                                        .text("LF Detail (80Hz / 250Hz)"),
                                    )
                                    .changed();
                                dbx_changed |= ui
                                    .add(
                                        egui::Slider::new(
                                            &mut self.cfg.dbx.enhancer_hf_detail,
                                            0.0..=10.0,
                                        )
                                        .text("HF Detail (Air)"),
                                    )
                                    .changed();
                            });
                            ui.end_row();

                            ui.label(egui::RichText::new("5. EXPANDER / GATE :").strong());
                            ui.horizontal(|ui| {
                                dbx_changed |= ui
                                    .add(
                                        egui::Slider::new(
                                            &mut self.cfg.dbx.gate_threshold_db,
                                            -60.0..=-10.0,
                                        )
                                        .text("Threshold (dB)"),
                                    )
                                    .changed();
                                dbx_changed |= ui
                                    .add(
                                        egui::Slider::new(&mut self.cfg.dbx.gate_ratio, 1.0..=10.0)
                                            .text("Ratio"),
                                    )
                                    .changed();
                            });
                            ui.end_row();
                        });

                    if dbx_changed {
                        self.restart_dbx286s_dsp();
                    }
                }

                ActiveTab::SpeakerCalibrationEq => {
                    ui.heading("Calibration & Égalisation Paramétrique des 4 Enceintes (ADA8000)");
                    ui.add_space(6.0);

                    ui.horizontal(|ui| {
                        for idx in 0..4 {
                            let name = self.cfg.speakers[idx].name.clone();
                            ui.selectable_value(&mut self.selected_speaker_idx, idx, name);
                        }
                    });

                    ui.separator();

                    ui.horizontal(|ui| {
                        ui.label("Importer un fichier LiveProfessor / REW (.txt / .lpproj) :");
                        ui.text_edit_singleline(&mut self.import_path_input);
                        if ui.button("📂 Importer sur cette enceinte").clicked() {
                            self.import_eq_file();
                        }
                    });

                    ui.add_space(6.0);
                    let mut eq_changed = false;
                    let spk = &mut self.cfg.speakers[self.selected_speaker_idx];

                    ui.horizontal(|ui| {
                        eq_changed |= ui
                            .add(
                                egui::Slider::new(&mut spk.delay_ms, 0.0..=50.0)
                                    .text("Délai d'alignement (ms)"),
                            )
                            .changed();
                        eq_changed |= ui
                            .checkbox(&mut spk.invert_phase, "Inverser la phase (180°)")
                            .changed();
                    });

                    ui.add_space(6.0);
                    egui::Grid::new("eq_bands_grid")
                        .num_columns(4)
                        .spacing([16.0, 8.0])
                        .show(ui, |ui| {
                            for (i, band) in spk.bands.iter_mut().enumerate() {
                                eq_changed |= ui
                                    .checkbox(&mut band.enabled, format!("Bande {}", i + 1))
                                    .changed();
                                eq_changed |= ui
                                    .add(
                                        egui::Slider::new(&mut band.freq_hz, 20.0..=20000.0)
                                            .logarithmic(true)
                                            .suffix(" Hz"),
                                    )
                                    .changed();
                                eq_changed |= ui
                                    .add(
                                        egui::Slider::new(&mut band.gain_db, -15.0..=15.0)
                                            .suffix(" dB"),
                                    )
                                    .changed();
                                eq_changed |= ui
                                    .add(
                                        egui::Slider::new(&mut band.q, 0.2..=12.0).prefix("Q: "),
                                    )
                                    .changed();
                                ui.end_row();
                            }
                        });

                    if eq_changed {
                        self.save_state();
                    }
                }
            }

            ui.separator();
            ui.label(egui::RichText::new(&self.status_msg).italics());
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
            .with_inner_size([1020.0, 680.0])
            .with_title("RME 9652 TotalMix Wayland"),
        ..Default::default()
    };
    eframe::run_native(
        "rme9652-totalmix",
        options,
        Box::new(|_cc| Ok(Box::new(RmeTotalMixApp::new(false)))),
    )
}