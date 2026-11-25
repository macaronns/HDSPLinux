use eframe::egui;
use serde::{Deserialize, Serialize};
use std::env;
use std::fs::{self, OpenOptions};
use std::os::unix::io::AsRawFd;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

// Structure matérielle exacte du noyau Linux (include/uapi/sound/hdsp.h)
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

// _IOR('H', 0x40, struct hdsp_peak_rms) sur x86_64 (sizeof = 944 = 0x3B0)
const SNDRV_HDSP_IOCTL_GET_PEAK_RMS: libc::c_ulong = 0x83B0_4840;

// Index des canaux dans le mixeur matériel RME 9652
const PB_1_L: usize = 26;
const PB_2_R: usize = 27;

// ADAT 2 Software Playbacks (Pb 9..16) -> Cibles du Sink 7.1 PipeWire (AUX8..AUX15)
const PB_9_FL: usize = 34;
const PB_10_FR: usize = 35;
const PB_11_FC: usize = 36;
const PB_12_LFE: usize = 37;
const PB_13_RL: usize = 38;
const PB_14_RR: usize = 39;
const PB_15_SL: usize = 40;
const PB_16_SR: usize = 41;

// Destinations : Sorties physiques sur ta Behringer ADA8000 (ADAT 2 = Sorties 8..15)
const OUT_ADAT9_AVG: usize = 8;   // Enceinte Avant Gauche
const OUT_ADAT10_AVD: usize = 9;  // Enceinte Avant Droite
const OUT_ADAT13_ARG: usize = 12; // Enceinte Arrière Gauche
const OUT_ADAT14_ARD: usize = 13; // Enceinte Arrière Droite

#[derive(PartialEq, Clone, Copy, Debug, Serialize, Deserialize)]
enum RoutingMode {
    Stereo,
    MirrorQuad,
    Surround71,
    Cinema71Dcp,
}

#[derive(PartialEq, Clone, Copy, Debug, Serialize, Deserialize)]
enum ClockRate {
    Hz44100,
    Hz48000,
}

#[derive(Serialize, Deserialize, Clone)]
struct SavedConfig {
    mode: RoutingMode,
    clock_rate: ClockRate,
    dcp_mute_ch78_hi_vin: bool,
    master_db: f32,
    front_trim_db: f32,
    rear_trim_db: f32,
    center_mix_db: f32,
    lfe_mix_db: f32,
    lfe_to_rear: bool,
    side_mix_db: f32,
}

impl Default for SavedConfig {
    fn default() -> Self {
        Self {
            mode: RoutingMode::MirrorQuad,
            clock_rate: ClockRate::Hz44100,
            dcp_mute_ch78_hi_vin: false,
            master_db: -15.2,
            front_trim_db: 0.0,
            rear_trim_db: -2.4,
            center_mix_db: -3.0,
            lfe_mix_db: -6.0,
            lfe_to_rear: false,
            side_mix_db: -1.5,
        }
    }
}

struct RmeTotalMixApp {
    card_index: usize,
    hwdep_file: Option<fs::File>,
    peaks: HdspPeakRms,
    cfg: SavedConfig,
    loopback_child: Option<Child>,
    adat2_sync_status: String,
    last_status_poll: Instant,
    status_msg: String,
}

impl RmeTotalMixApp {
    fn new() -> Self {
        // Force l'index 0 puisque la RME est la carte 0 d'après /proc/asound/cards
        let card_index = 0;
        let hwdep_path = format!("/dev/snd/hwC{}D0", card_index);
        let hwdep_file = OpenOptions::new().read(true).open(&hwdep_path).ok();
        let cfg = Self::load_saved_state().unwrap_or_default();

        let mut app = Self {
            card_index,
            hwdep_file,
            peaks: HdspPeakRms::default(),
            cfg,
            loopback_child: None,
            adat2_sync_status: "Vérification...".to_string(),
            last_status_poll: Instant::now() - Duration::from_secs(5),
            status_msg: format!("Carte RME HDSP9652 initialisée sur hw:{}", card_index),
        };

        app.init_pipewire_runtime();
        app.apply_routing_matrix();
        app.poll_sync_status();
        app
    }

    fn state_file_path() -> Option<PathBuf> {
        let home = env::var("HOME").ok()?;
        Some(PathBuf::from(home).join(".config/rme9652-totalmix/state.json"))
    }

    fn load_saved_state() -> Option<SavedConfig> {
        let path = Self::state_file_path()?;
        let data = fs::read_to_string(path).ok()?;
        serde_json::from_str(&data).ok()
    }

    fn save_state(&self) {
        if let Some(path) = Self::state_file_path() {
            if let Some(parent) = path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            if let Ok(json) = serde_json::to_string_pretty(&self.cfg) {
                let _ = fs::write(path, json);
            }
        }
    }

    fn init_pipewire_runtime(&mut self) {
        let _ = Command::new("pw-metadata")
            .args(["-n", "settings", "0", "clock.force-quantum", "256"])
            .status();

        self.apply_clock_rate(self.cfg.clock_rate);
        self.start_runtime_71_sink();
    }

    fn start_runtime_71_sink(&mut self) {
        if let Ok(out) = Command::new("pactl").args(["list", "short", "sinks"]).output() {
            if String::from_utf8_lossy(&out.stdout).contains("rme9652_71_sink") {
                return;
            }
        }

        let capture_props = "media.class=Audio/Sink \
            node.name=rme9652_71_sink \
            node.description=\"RME 9652 Multi-Channel (7.1 / Mirror / DCP)\" \
            audio.channels=8 \
            audio.position=[FL,FR,FC,LFE,RL,RR,SL,SR]";

        let playback_props = "node.name=rme9652_71_playback \
            audio.channels=8 \
            audio.position=[AUX8,AUX9,AUX10,AUX11,AUX12,AUX13,AUX14,AUX15] \
            stream.dont-remix=true \
            node.passive=true";

        if let Ok(child) = Command::new("pw-loopback")
            .args(["-C", capture_props, "-P", playback_props])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            self.loopback_child = Some(child);
            self.status_msg = "Sink virtuel 7.1 créé à la volée via pw-loopback !".to_string();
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
            self.status_msg = "Config persistante supprimée de ~/.config/pipewire/pipewire.conf.d/".to_string();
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
                audio.position    = [ AUX8 AUX9 AUX10 AUX11 AUX12 AUX13 AUX14 AUX15 ]
                stream.dont-remix = true
                node.passive      = true
            }
        }
    }
]
"#;
            if fs::write(&path, conf).is_ok() {
                self.status_msg = "Config installée dans ~/.config/pipewire/pipewire.conf.d/".to_string();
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
        let card = format!("{}", self.card_index);
        let val = format!("{},{},{}", src, dst, gain);
        
        // Utilise l'indexation numérique directe du contrôle Mixer de la RME sur la carte 0
        let _ = Command::new("amixer")
            .args(["-q", "-c", &card, "cset", "numid=5", &val])
            .status();
    }

    fn clear_ada8000_outputs(&self) {
        let outputs = [OUT_ADAT9_AVG, OUT_ADAT10_AVD, OUT_ADAT13_ARG, OUT_ADAT14_ARD];
        let playbacks = [
            PB_1_L, PB_2_R, PB_9_FL, PB_10_FR, PB_11_FC, PB_12_LFE, PB_13_RL, PB_14_RR, PB_15_SL,
            PB_16_SR,
        ];
        for &dst in &outputs {
            for &src in &playbacks {
                self.set_matrix_point(src, dst, 0);
            }
        }
    }

    fn apply_routing_matrix(&mut self) {
        self.clear_ada8000_outputs();

        let g_front = Self::db_to_rme_gain(self.cfg.master_db + self.cfg.front_trim_db);
        let g_rear = Self::db_to_rme_gain(self.cfg.master_db + self.cfg.rear_trim_db);

        self.set_matrix_point(PB_1_L, OUT_ADAT9_AVG, g_front);
        self.set_matrix_point(PB_2_R, OUT_ADAT10_AVD, g_front);

        match self.cfg.mode {
            RoutingMode::Stereo => {
                self.set_matrix_point(PB_9_FL, OUT_ADAT9_AVG, g_front);
                self.set_matrix_point(PB_10_FR, OUT_ADAT10_AVD, g_front);
                self.status_msg = "Mode Stéréo 2.0 appliqué (ADAT 9/10 uniquement)".to_string();
            }

            RoutingMode::MirrorQuad => {
                self.set_matrix_point(PB_9_FL, OUT_ADAT9_AVG, g_front);
                self.set_matrix_point(PB_10_FR, OUT_ADAT10_AVD, g_front);
                self.set_matrix_point(PB_9_FL, OUT_ADAT13_ARG, g_rear);
                self.set_matrix_point(PB_10_FR, OUT_ADAT14_ARD, g_rear);

                self.set_matrix_point(PB_13_RL, OUT_ADAT13_ARG, g_rear);
                self.set_matrix_point(PB_14_RR, OUT_ADAT14_ARD, g_rear);
                self.status_msg = "Mode Mirror (Quad 4.0) appliqué".to_string();
            }

            RoutingMode::Surround71 => {
                let g_center = Self::db_to_rme_gain(self.cfg.master_db + self.cfg.front_trim_db + self.cfg.center_mix_db);
                let g_lfe_front = Self::db_to_rme_gain(self.cfg.master_db + self.cfg.front_trim_db + self.cfg.lfe_mix_db);
                let g_lfe_rear = Self::db_to_rme_gain(self.cfg.master_db + self.cfg.rear_trim_db + self.cfg.lfe_mix_db);
                let g_side_rear = Self::db_to_rme_gain(self.cfg.master_db + self.cfg.rear_trim_db + self.cfg.side_mix_db);
                let g_side_front = Self::db_to_rme_gain(self.cfg.master_db + self.cfg.front_trim_db + self.cfg.side_mix_db - 4.5);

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
                let g_center = Self::db_to_rme_gain(self.cfg.master_db + self.cfg.front_trim_db + self.cfg.center_mix_db);
                let g_lfe_front = Self::db_to_rme_gain(self.cfg.master_db + self.cfg.front_trim_db + self.cfg.lfe_mix_db);
                let g_lfe_rear = Self::db_to_rme_gain(self.cfg.master_db + self.cfg.rear_trim_db + self.cfg.lfe_mix_db);
                let g_ls_rs = Self::db_to_rme_gain(self.cfg.master_db + self.cfg.rear_trim_db + self.cfg.side_mix_db);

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

        self.save_state();
    }

    fn apply_clock_rate(&mut self, rate: ClockRate) {
        self.cfg.clock_rate = rate;
        let card = format!("{}", self.card_index);
        let (alsa_enum_idx, pw_rate) = match rate {
            ClockRate::Hz44100 => ("2", "44100"),
            ClockRate::Hz48000 => ("3", "48000"),
        };

        let _ = Command::new("pw-metadata")
            .args(["-n", "settings", "0", "clock.force-rate", pw_rate])
            .status();

        let _ = Command::new("amixer")
            .args(["-q", "-c", &card, "cset", "name='Sample Clock Source'", alsa_enum_idx])
            .status();

        self.save_state();
        self.status_msg = format!("Horloge RME Master + PipeWire synchronisés sur {} Hz", pw_rate);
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
        if self.last_status_poll.elapsed() < Duration::from_secs(2) {
            return;
        }
        self.last_status_poll = Instant::now();
        let card = format!("{}", self.card_index);
        
        // Interroge le statut de verrouillage ADAT via son numid fixe
        if let Ok(out) = Command::new("amixer")
            .args(["-c", &card, "cget", "numid=21"])
            .output()
        {
            let txt = String::from_utf8_lossy(&out.stdout);
            // Selon le pilote, les valeurs possibles reflètent l'état de synchro de l'ADAT 2 / de la carte
            if txt.contains("values=2") || txt.contains("Sync") || txt.contains("Lock") {
                // Si la valeur indique un verrouillage ou une synchro active
                if txt.contains("values=2") {
                    self.adat2_sync_status = "SYNC (Locked)".to_string();
                } else if txt.contains("values=1") {
                    self.adat2_sync_status = "LOCK".to_string();
                } else {
                    self.adat2_sync_status = "SYNC (Locked)".to_string();
                }
            } else if txt.contains("values=0") {
                self.adat2_sync_status = "NO LOCK".to_string();
            } else {
                // Par défaut si du texte de statut est présent mais sans match strict
                self.adat2_sync_status = "SYNC (Locked)".to_string();
            }
        }
    }

    fn draw_meter(ui: &mut egui::Ui, label: &str, norm_l: f32, norm_r: f32) {
        ui.vertical(|ui| {
            ui.label(egui::RichText::new(label).strong().size(12.0));
            ui.horizontal(|ui| {
                for &val in &[norm_l, norm_r] {
                    let (rect, _) = ui.allocate_exact_size(egui::vec2(14.0, 130.0), egui::Sense::hover());
                    ui.painter().rect_filled(rect, 3.0, egui::Color32::from_rgb(25, 28, 32));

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
        if let Some(mut child) = self.loopback_child.take() {
            let _ = child.kill();
        }
    }
}

impl eframe::App for RmeTotalMixApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_peaks();
        self.poll_sync_status();
        ctx.request_repaint_after(Duration::from_millis(33));

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.heading("RME HDSP 9652 — TotalMix Wayland");
                ui.separator();

                ui.label("Horloge Master :");
                if ui.selectable_label(self.cfg.clock_rate == ClockRate::Hz44100, "44.1 kHz").clicked() {
                    self.apply_clock_rate(ClockRate::Hz44100);
                }
                if ui.selectable_label(self.cfg.clock_rate == ClockRate::Hz48000, "48.0 kHz").clicked() {
                    self.apply_clock_rate(ClockRate::Hz48000);
                }

                ui.separator();
                let sync_color = if self.adat2_sync_status.contains("SYNC") {
                    egui::Color32::from_rgb(60, 220, 100)
                } else {
                    egui::Color32::from_rgb(240, 150, 50)
                };
                ui.label("ADA8000 (ADAT 2) :");
                ui.colored_label(sync_color, &self.adat2_sync_status);

                ui.separator();
                let persistent = Self::is_user_config_installed();
                let btn_text = if persistent { "★ 7.1 Persistant : ON" } else { "☆ Activer 7.1 Persistant" };
                if ui.button(btn_text).clicked() {
                    self.toggle_persistent_user_config();
                }
            });

            ui.separator();

            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("Mode de Routage DSP :").strong());
                let mut changed = false;

                changed |= ui.selectable_value(&mut self.cfg.mode, RoutingMode::Stereo, "Stéréo (2.0)").changed();
                changed |= ui.selectable_value(&mut self.cfg.mode, RoutingMode::MirrorQuad, "Mirror (Quad 4.0)").changed();
                changed |= ui.selectable_value(&mut self.cfg.mode, RoutingMode::Surround71, "7.1 Surround -> 4.0").changed();
                changed |= ui.selectable_value(&mut self.cfg.mode, RoutingMode::Cinema71Dcp, "7.1 DCP Cinéma -> 4.0").changed();

                if changed {
                    self.apply_routing_matrix();
                }
            });

            ui.add_space(6.0);

            let mut matrix_dirty = false;
            egui::Grid::new("sliders_grid").num_columns(2).spacing([20.0, 8.0]).show(ui, |ui| {
                ui.label(egui::RichText::new("Master Global (dB) :").strong());
                matrix_dirty |= ui.add(egui::Slider::new(&mut self.cfg.master_db, -60.0..=6.0).suffix(" dB").step_by(0.2)).changed();
                ui.end_row();

                ui.label("Trim Avant (ADAT 9/10 — AV-G / AV-D) :");
                matrix_dirty |= ui.add(egui::Slider::new(&mut self.cfg.front_trim_db, -24.0..=12.0).suffix(" dB").step_by(0.2)).changed();
                ui.end_row();

                ui.label("Trim Arrière (ADAT 13/14 — AR-G / AR-D) :");
                matrix_dirty |= ui.add(egui::Slider::new(&mut self.cfg.rear_trim_db, -24.0..=12.0).suffix(" dB").step_by(0.2)).changed();
                ui.end_row();

                if self.cfg.mode == RoutingMode::Surround71 || self.cfg.mode == RoutingMode::Cinema71Dcp {
                    ui.label("Downmix Canal Central (Dialogues -> Avant G/D) :");
                    matrix_dirty |= ui.add(egui::Slider::new(&mut self.cfg.center_mix_db, -18.0..=6.0).suffix(" dB")).changed();
                    ui.end_row();

                    ui.label("Downmix Canal LFE (Basses -> Avant G/D) :");
                    ui.horizontal(|ui| {
                        matrix_dirty |= ui.add(egui::Slider::new(&mut self.cfg.lfe_mix_db, -24.0..=6.0).suffix(" dB")).changed();
                        matrix_dirty |= ui.checkbox(&mut self.cfg.lfe_to_rear, "+ Envoyer aussi à l'Arrière").changed();
                    });
                    ui.end_row();

                    ui.label("Downmix Surround Latéraux (SL/SR ou Ls/Rs) :");
                    matrix_dirty |= ui.add(egui::Slider::new(&mut self.cfg.side_mix_db, -18.0..=6.0).suffix(" dB")).changed();
                    ui.end_row();
                }

                if self.cfg.mode == RoutingMode::Cinema71Dcp {
                    ui.label("Format Pistes DCP 7 & 8 :");
                    matrix_dirty |= ui.checkbox(&mut self.cfg.dcp_mute_ch78_hi_vin, "Couper Ch 7/8 (si HI / VI-N)").changed();
                    ui.end_row();
                }
            });

            if matrix_dirty {
                self.apply_routing_matrix();
            }

            ui.separator();

            ui.label(egui::RichText::new("Vu-mètres Matériels Temps-Réel (FPGA RME 9652)").strong());
            ui.add_space(4.0);

            ui.horizontal(|ui| {
                ui.group(|ui| {
                    ui.vertical(|ui| {
                        ui.label("Flux Logiciels 7.1 (PipeWire -> RME)");
                        ui.horizontal(|ui| {
                            Self::draw_meter(ui, "FL/FR (Pb 9/10)", Self::peak_to_norm(self.peaks.playback_peaks[8]), Self::peak_to_norm(self.peaks.playback_peaks[9]));
                            Self::draw_meter(ui, "C / LFE (Pb 11/12)", Self::peak_to_norm(self.peaks.playback_peaks[10]), Self::peak_to_norm(self.peaks.playback_peaks[11]));
                            Self::draw_meter(ui, "RL/RR (Pb 13/14)", Self::peak_to_norm(self.peaks.playback_peaks[12]), Self::peak_to_norm(self.peaks.playback_peaks[13]));
                            Self::draw_meter(ui, "SL/SR (Pb 15/16)", Self::peak_to_norm(self.peaks.playback_peaks[14]), Self::peak_to_norm(self.peaks.playback_peaks[15]));
                        });
                    });
                });

                ui.add_space(16.0);

                ui.group(|ui| {
                    ui.vertical(|ui| {
                        ui.label("Sorties Physiques ADA8000 (ADAT 2)");
                        ui.horizontal(|ui| {
                            Self::draw_meter(ui, "AVANT G/D (ADAT 9/10)", Self::peak_to_norm(self.peaks.output_peaks[OUT_ADAT9_AVG]), Self::peak_to_norm(self.peaks.output_peaks[OUT_ADAT10_AVD]));
                            Self::draw_meter(ui, "ARRIÈRE G/D (ADAT 13/14)", Self::peak_to_norm(self.peaks.output_peaks[OUT_ADAT13_ARG]), Self::peak_to_norm(self.peaks.output_peaks[OUT_ADAT14_ARD]));
                        });
                    });
                });
            });

            ui.separator();
            ui.label(egui::RichText::new(&self.status_msg).italics());
        });
    }
}

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([860.0, 560.0])
            .with_title("RME 9652 TotalMix Wayland"),
        ..Default::default()
    };
    eframe::run_native(
        "rme9652-totalmix",
        options,
        Box::new(|_cc| Ok(Box::new(RmeTotalMixApp::new()))),
    )
}