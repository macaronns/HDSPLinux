use eframe::egui;
use std::fs::{self, OpenOptions};
use std::os::unix::io::AsRawFd;
use std::process::Command;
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
// Sources : 0..25 = Entrées physiques | 26..51 = Playbacks logiciels (Pb 1..26)
const PB_1_L: usize = 26;
const PB_2_R: usize = 27;

// ADAT 2 Software Playbacks (Pb 9..16) -> Cibles du Sink 7.1 PipeWire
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

#[derive(PartialEq, Clone, Copy, Debug)]
enum RoutingMode {
    Stereo,
    MirrorQuad,
    Surround71,
    Cinema71Dcp,
}

#[derive(PartialEq, Clone, Copy, Debug)]
enum ClockRate {
    Hz44100,
    Hz48000,
}

struct RmeTotalMixApp {
    card_index: usize,
    hwdep_file: Option<fs::File>,
    peaks: HdspPeakRms,

    mode: RoutingMode,
    clock_rate: ClockRate,
    dcp_mute_ch78_hi_vin: bool, // En DCP 8ch, Ch7/8 = parfois HI/VI-N au lieu de Lrs/Rrs

    // Gains en dB (comme sur ton TotalMix Windows)
    master_db: f32,
    front_trim_db: f32,  // Trim Avant (ADAT 9/10)
    rear_trim_db: f32,   // Trim Arrière (ADAT 13/14)
    center_mix_db: f32,  // Niveau de voix (C) injecté dans Avant G/D (-3 dB par défaut)
    lfe_mix_db: f32,     // Niveau LFE injecté dans Avant G/D (-6 dB par défaut)
    lfe_to_rear: bool,   // Envoyer aussi le LFE dans les enceintes Arrière
    side_mix_db: f32,    // Niveau Surround Latéral injecté dans Arrière G/D

    adat2_sync_status: String,
    last_status_poll: Instant,
    status_msg: String,
}

impl RmeTotalMixApp {
    fn new() -> Self {
        let card_index = Self::detect_rme_card().unwrap_or(1);
        let hwdep_path = format!("/dev/snd/hwC{}D0", card_index);
        let hwdep_file = OpenOptions::new().read(true).open(&hwdep_path).ok();

        let mut app = Self {
            card_index,
            hwdep_file,
            peaks: HdspPeakRms::default(),
            mode: RoutingMode::MirrorQuad,
            clock_rate: ClockRate::Hz44100,
            dcp_mute_ch78_hi_vin: false,
            master_db: -15.2, // Valeur issue de ta capture TotalMix Windows
            front_trim_db: 0.0,
            rear_trim_db: -2.4, // -15.2 - 2.4 = -17.6 dB sur ADAT 13/14 comme sur Windows
            center_mix_db: -3.0,
            lfe_mix_db: -6.0,
            lfe_to_rear: false,
            side_mix_db: -1.5,
            adat2_sync_status: "Vérification...".to_string(),
            last_status_poll: Instant::now() - Duration::from_secs(5),
            status_msg: format!("Carte RME HDSP9652 détectée sur hw:{}", card_index),
        };

        app.apply_routing_matrix();
        app.poll_sync_status();
        app
    }

    fn detect_rme_card() -> Option<usize> {
        let content = fs::read_to_string("/proc/asound/cards").ok()?;
        for line in content.lines() {
            if line.contains("HDSP") || line.contains("RME") || line.contains("9652") {
                let idx_str = line.trim().split_whitespace().next()?;
                if let Ok(idx) = idx_str.parse::<usize>() {
                    return Some(idx);
                }
            }
        }
        None
    }

    // Convertit un gain en dB (-60.0 à +6.0) en valeur matérielle RME (0..65535, 32768 = 0 dB)
    fn db_to_rme_gain(db: f32) -> u32 {
        if db <= -60.0 {
            0
        } else {
            let linear = 32768.0 * 10.0_f32.powf(db / 20.0);
            linear.clamp(0.0, 65535.0) as u32
        }
    }

    // Convertit un pic 32-bit du FPGA en échelle 0.0..1.0 (logarithmique -60 dB à 0 dB)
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
        let _ = Command::new("amixer")
            .args(["-q", "-c", &card, "cset", "name='Mixer'", &val])
            .status();
    }

    // Remet à zéro les routes de Playback vers les sorties de l'ADA8000 (ADAT 2 : Out 8..15)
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

        let g_front = Self::db_to_rme_gain(self.master_db + self.front_trim_db);
        let g_rear = Self::db_to_rme_gain(self.master_db + self.rear_trim_db);

        // Secours permanent : Playback 1/2 vers Avant G/D (pour les apps ALSA directes)
        self.set_matrix_point(PB_1_L, OUT_ADAT9_AVG, g_front);
        self.set_matrix_point(PB_2_R, OUT_ADAT10_AVD, g_front);

        match self.mode {
            RoutingMode::Stereo => {
                // Stéréo uniquement sur les enceintes Avant (ADAT 9/10)
                self.set_matrix_point(PB_9_FL, OUT_ADAT9_AVG, g_front);
                self.set_matrix_point(PB_10_FR, OUT_ADAT10_AVD, g_front);
                self.status_msg = "Mode Stéréo 2.0 appliqué (ADAT 9/10 uniquement)".to_string();
            }

            RoutingMode::MirrorQuad => {
                // Reproduit exactement ta matrice Windows :
                // 1) Pb 9/10 copié sur Avant (ADAT 9/10) ET Arrière (ADAT 13/14)
                self.set_matrix_point(PB_9_FL, OUT_ADAT9_AVG, g_front);
                self.set_matrix_point(PB_10_FR, OUT_ADAT10_AVD, g_front);
                self.set_matrix_point(PB_9_FL, OUT_ADAT13_ARG, g_rear);
                self.set_matrix_point(PB_10_FR, OUT_ADAT14_ARD, g_rear);

                // 2) Pb 13/14 actif sur Arrière (ADAT 13/14)
                self.set_matrix_point(PB_13_RL, OUT_ADAT13_ARG, g_rear);
                self.set_matrix_point(PB_14_RR, OUT_ADAT14_ARD, g_rear);
                self.status_msg =
                    "Mode Mirror (Quad 4.0) appliqué : Pb 9/10 dupliqué sur ADAT 9/10 et 13/14"
                        .to_string();
            }

            RoutingMode::Surround71 => {
                // 7.1 Standard (FL, FR, FC, LFE, RL, RR, SL, SR) -> Downmixé dans tes 4 enceintes
                let g_center =
                    Self::db_to_rme_gain(self.master_db + self.front_trim_db + self.center_mix_db);
                let g_lfe_front =
                    Self::db_to_rme_gain(self.master_db + self.front_trim_db + self.lfe_mix_db);
                let g_lfe_rear =
                    Self::db_to_rme_gain(self.master_db + self.rear_trim_db + self.lfe_mix_db);
                let g_side_rear =
                    Self::db_to_rme_gain(self.master_db + self.rear_trim_db + self.side_mix_db);
                let g_side_front = Self::db_to_rme_gain(
                    self.master_db + self.front_trim_db + self.side_mix_db - 4.5,
                );

                // Avant G/D (FL/FR)
                self.set_matrix_point(PB_9_FL, OUT_ADAT9_AVG, g_front);
                self.set_matrix_point(PB_10_FR, OUT_ADAT10_AVD, g_front);

                // Canal Central (FC - dialogues) réparti à égalité sur Avant G + Avant D
                self.set_matrix_point(PB_11_FC, OUT_ADAT9_AVG, g_center);
                self.set_matrix_point(PB_11_FC, OUT_ADAT10_AVD, g_center);

                // Canal LFE (basses) injecté dans Avant G + D (et Arrière si coché)
                self.set_matrix_point(PB_12_LFE, OUT_ADAT9_AVG, g_lfe_front);
                self.set_matrix_point(PB_12_LFE, OUT_ADAT10_AVD, g_lfe_front);
                if self.lfe_to_rear {
                    self.set_matrix_point(PB_12_LFE, OUT_ADAT13_ARG, g_lfe_rear);
                    self.set_matrix_point(PB_12_LFE, OUT_ADAT14_ARD, g_lfe_rear);
                }

                // Arrière G/D (RL/RR)
                self.set_matrix_point(PB_13_RL, OUT_ADAT13_ARG, g_rear);
                self.set_matrix_point(PB_14_RR, OUT_ADAT14_ARD, g_rear);

                // Latéraux (SL/SR) mixés dans Arrière G/D + légère présence Avant G/D
                self.set_matrix_point(PB_15_SL, OUT_ADAT13_ARG, g_side_rear);
                self.set_matrix_point(PB_16_SR, OUT_ADAT14_ARD, g_side_rear);
                self.set_matrix_point(PB_15_SL, OUT_ADAT9_AVG, g_side_front);
                self.set_matrix_point(PB_16_SR, OUT_ADAT10_AVD, g_side_front);

                self.status_msg =
                    "Mode 7.1 Surround -> Downmix 4.0 actif (Centre + LFE + Sides redirigés)"
                        .to_string();
            }

            RoutingMode::Cinema71Dcp => {
                // 7.1 DCP Cinéma : Ch1=L, Ch2=R, Ch3=C, Ch4=LFE, Ch5=Ls, Ch6=Rs, Ch7=Lrs(ou HI), Ch8=Rrs(ou VI-N)
                let g_center =
                    Self::db_to_rme_gain(self.master_db + self.front_trim_db + self.center_mix_db);
                let g_lfe_front =
                    Self::db_to_rme_gain(self.master_db + self.front_trim_db + self.lfe_mix_db);
                let g_lfe_rear =
                    Self::db_to_rme_gain(self.master_db + self.rear_trim_db + self.lfe_mix_db);
                let g_ls_rs =
                    Self::db_to_rme_gain(self.master_db + self.rear_trim_db + self.side_mix_db);

                // L / R -> Avant G/D
                self.set_matrix_point(PB_9_FL, OUT_ADAT9_AVG, g_front);
                self.set_matrix_point(PB_10_FR, OUT_ADAT10_AVD, g_front);

                // C (Centre) -> Avant G + Avant D
                self.set_matrix_point(PB_11_FC, OUT_ADAT9_AVG, g_center);
                self.set_matrix_point(PB_11_FC, OUT_ADAT10_AVD, g_center);

                // LFE -> Avant G/D (+ Arrière si activé)
                self.set_matrix_point(PB_12_LFE, OUT_ADAT9_AVG, g_lfe_front);
                self.set_matrix_point(PB_12_LFE, OUT_ADAT10_AVD, g_lfe_front);
                if self.lfe_to_rear {
                    self.set_matrix_point(PB_12_LFE, OUT_ADAT13_ARG, g_lfe_rear);
                    self.set_matrix_point(PB_12_LFE, OUT_ADAT14_ARD, g_lfe_rear);
                }

                // En DCP, Ch 5/6 (Pb 13/14) sont Ls / Rs (Left/Right Surround)
                self.set_matrix_point(PB_13_RL, OUT_ADAT13_ARG, g_ls_rs);
                self.set_matrix_point(PB_14_RR, OUT_ADAT14_ARD, g_ls_rs);

                // En DCP, Ch 7/8 (Pb 15/16) sont Lrs / Rrs (Rear Surround) OU pistes HI/VI-N
                if !self.dcp_mute_ch78_hi_vin {
                    self.set_matrix_point(PB_15_SL, OUT_ADAT13_ARG, g_rear);
                    self.set_matrix_point(PB_16_SR, OUT_ADAT14_ARD, g_rear);
                }

                self.status_msg =
                    "Mode 7.1 DCP Cinéma -> Downmix 4.0 actif (L/R/C/LFE/Ls/Rs/Lrs)".to_string();
            }
        }
    }

    // Bascule simultanément l'horloge Master interne de la RME ET la fréquence de PipeWire
    fn apply_clock_rate(&mut self, rate: ClockRate) {
        self.clock_rate = rate;
        let card = format!("{}", self.card_index);

        // Dans snd-hdsp : "Sample Clock Source" -> 2 = "Internal 44.1 kHz", 3 = "Internal 48.0 kHz"
        let (alsa_enum_idx, pw_rate) = match rate {
            ClockRate::Hz44100 => ("2", "44100"),
            ClockRate::Hz48000 => ("3", "48000"),
        };

        // 1. Force PipeWire à basculer immédiatement sans rééchantillonnage conflictuel
        let _ = Command::new("pw-metadata")
            .args(["-n", "settings", "0", "clock.force-rate", pw_rate])
            .status();

        // 2. Bascule l'horloge Master de la RME 9652 (l'ADA8000 en Slave suit via Toslink)
        let _ = Command::new("amixer")
            .args([
                "-q",
                "-c",
                &card,
                "cset",
                "name='Sample Clock Source'",
                alsa_enum_idx,
            ])
            .status();

        self.status_msg = format!(
            "Horloge RME Master + PipeWire synchronisés sur {} Hz",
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
        if self.last_status_poll.elapsed() < Duration::from_secs(2) {
            return;
        }
        self.last_status_poll = Instant::now();
        let card = format!("{}", self.card_index);
        if let Ok(out) = Command::new("amixer")
            .args(["-c", &card, "cget", "name='ADAT2 Sync Check'"])
            .output()
        {
            let txt = String::from_utf8_lossy(&out.stdout);
            if txt.contains("values=2") {
                self.adat2_sync_status = "SYNC (Locked)".to_string();
            } else if txt.contains("values=1") {
                self.adat2_sync_status = "LOCK".to_string();
            } else {
                self.adat2_sync_status = "NO LOCK".to_string();
            }
        }
    }

    fn draw_meter(ui: &mut egui::Ui, label: &str, norm_l: f32, norm_r: f32) {
        ui.vertical(|ui| {
            ui.label(egui::RichText::new(label).strong().size(12.0));
            ui.horizontal(|ui| {
                for &val in &[norm_l, norm_r] {
                    let (rect, _) =
                        ui.allocate_exact_size(egui::vec2(14.0, 130.0), egui::Sense::hover());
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

impl eframe::App for RmeTotalMixApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_peaks();
        self.poll_sync_status();
        ctx.request_repaint_after(Duration::from_millis(33)); // ~30 FPS fluide pour les vu-mètres

        egui::CentralPanel::default().show(ctx, |ui| {
            // 1. BANDEAU SUPÉRIEUR : HORLOGE & ÉTAT ADA8000
            ui.horizontal(|ui| {
                ui.heading("RME HDSP 9652 — TotalMix Wayland");
                ui.separator();

                ui.label("Horloge Master (RME + PipeWire) :");
                if ui
                    .selectable_label(self.clock_rate == ClockRate::Hz44100, "44.1 kHz")
                    .clicked()
                {
                    self.apply_clock_rate(ClockRate::Hz44100);
                }
                if ui
                    .selectable_label(self.clock_rate == ClockRate::Hz48000, "48.0 kHz")
                    .clicked()
                {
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
            });

            ui.separator();

            // 2. SÉLECTEUR DE MODE EN 1 CLIC
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("Mode de Routage DSP :").strong());
                let mut changed = false;

                changed |= ui
                    .selectable_value(&mut self.mode, RoutingMode::Stereo, "Stéréo (2.0)")
                    .changed();
                changed |= ui
                    .selectable_value(
                        &mut self.mode,
                        RoutingMode::MirrorQuad,
                        "Mirror (Quad 4.0)",
                    )
                    .changed();
                changed |= ui
                    .selectable_value(
                        &mut self.mode,
                        RoutingMode::Surround71,
                        "7.1 Surround -> 4.0",
                    )
                    .changed();
                changed |= ui
                    .selectable_value(
                        &mut self.mode,
                        RoutingMode::Cinema71Dcp,
                        "7.1 DCP Cinéma -> 4.0",
                    )
                    .changed();

                if changed {
                    self.apply_routing_matrix();
                }
            });

            ui.add_space(6.0);

            // 3. CONTRÔLES DE VOLUME & BALANCE DOWNMIX
            let mut matrix_dirty = false;
            egui::Grid::new("sliders_grid")
                .num_columns(2)
                .spacing([20.0, 8.0])
                .show(ui, |ui| {
                    ui.label(egui::RichText::new("Master Global (dB) :").strong());
                    matrix_dirty |= ui
                        .add(
                            egui::Slider::new(&mut self.master_db, -60.0..=6.0)
                                .suffix(" dB")
                                .step_by(0.2),
                        )
                        .changed();
                    ui.end_row();

                    ui.label("Trim Avant (ADAT 9/10 — AV-G / AV-D) :");
                    matrix_dirty |= ui
                        .add(
                            egui::Slider::new(&mut self.front_trim_db, -24.0..=12.0)
                                .suffix(" dB")
                                .step_by(0.2),
                        )
                        .changed();
                    ui.end_row();

                    ui.label("Trim Arrière (ADAT 13/14 — AR-G / AR-D) :");
                    matrix_dirty |= ui
                        .add(
                            egui::Slider::new(&mut self.rear_trim_db, -24.0..=12.0)
                                .suffix(" dB")
                                .step_by(0.2),
                        )
                        .changed();
                    ui.end_row();

                    if self.mode == RoutingMode::Surround71
                        || self.mode == RoutingMode::Cinema71Dcp
                    {
                        ui.label("Downmix Canal Central (Dialogues -> Avant G/D) :");
                        matrix_dirty |= ui
                            .add(
                                egui::Slider::new(&mut self.center_mix_db, -18.0..=6.0)
                                    .suffix(" dB"),
                            )
                            .changed();
                        ui.end_row();

                        ui.label("Downmix Canal LFE (Basses -> Avant G/D) :");
                        ui.horizontal(|ui| {
                            matrix_dirty |= ui
                                .add(
                                    egui::Slider::new(&mut self.lfe_mix_db, -24.0..=6.0)
                                        .suffix(" dB"),
                                )
                                .changed();
                            matrix_dirty |= ui
                                .checkbox(&mut self.lfe_to_rear, "+ Envoyer aussi à l'Arrière")
                                .changed();
                        });
                        ui.end_row();

                        ui.label("Downmix Surround Latéraux (SL/SR ou Ls/Rs) :");
                        matrix_dirty |= ui
                            .add(
                                egui::Slider::new(&mut self.side_mix_db, -18.0..=6.0).suffix(" dB"),
                            )
                            .changed();
                        ui.end_row();
                    }

                    if self.mode == RoutingMode::Cinema71Dcp {
                        ui.label("Format Pistes DCP 7 & 8 :");
                        matrix_dirty |= ui
                            .checkbox(
                                &mut self.dcp_mute_ch78_hi_vin,
                                "Couper Ch 7/8 (si le DCP contient HI / VI-N au lieu de Lrs/Rrs)",
                            )
                            .changed();
                        ui.end_row();
                    }
                });

            if matrix_dirty {
                self.apply_routing_matrix();
            }

            ui.separator();

            // 4. VU-MÈTRES MATÉRIELS (LECTURE DIRECTE FPGA RME)
            ui.label(egui::RichText::new("Vu-mètres Matériels Temps-Réel (FPGA RME 9652)").strong());
            ui.add_space(4.0);

            ui.horizontal(|ui| {
                // Playbacks logiciels 7.1 (Pb 9 à Pb 16 = index 8 à 15 dans playback_peaks)
                ui.group(|ui| {
                    ui.vertical(|ui| {
                        ui.label("Flux Logiciels 7.1 (PipeWire -> RME)");
                        ui.horizontal(|ui| {
                            Self::draw_meter(
                                ui,
                                "FL/FR\n(Pb 9/10)",
                                Self::peak_to_norm(self.peaks.playback_peaks[8]),
                                Self::peak_to_norm(self.peaks.playback_peaks[9]),
                            );
                            Self::draw_meter(
                                ui,
                                "C / LFE\n(Pb 11/12)",
                                Self::peak_to_norm(self.peaks.playback_peaks[10]),
                                Self::peak_to_norm(self.peaks.playback_peaks[11]),
                            );
                            Self::draw_meter(
                                ui,
                                "RL/RR (Ls/Rs)\n(Pb 13/14)",
                                Self::peak_to_norm(self.peaks.playback_peaks[12]),
                                Self::peak_to_norm(self.peaks.playback_peaks[13]),
                            );
                            Self::draw_meter(
                                ui,
                                "SL/SR (Lrs/Rrs)\n(Pb 15/16)",
                                Self::peak_to_norm(self.peaks.playback_peaks[14]),
                                Self::peak_to_norm(self.peaks.playback_peaks[15]),
                            );
                        });
                    });
                });

                ui.add_space(16.0);

                // Sorties Physiques ADA8000 (ADAT 9/10 et ADAT 13/14)
                ui.group(|ui| {
                    ui.vertical(|ui| {
                        ui.label("Sorties Physiques ADA8000 (ADAT 2)");
                        ui.horizontal(|ui| {
                            Self::draw_meter(
                                ui,
                                "AVANT G/D\n(ADAT 9/10)",
                                Self::peak_to_norm(self.peaks.output_peaks[OUT_ADAT9_AVG]),
                                Self::peak_to_norm(self.peaks.output_peaks[OUT_ADAT10_AVD]),
                            );
                            Self::draw_meter(
                                ui,
                                "ARRIÈRE G/D\n(ADAT 13/14)",
                                Self::peak_to_norm(self.peaks.output_peaks[OUT_ADAT13_ARG]),
                                Self::peak_to_norm(self.peaks.output_peaks[OUT_ADAT14_ARD]),
                            );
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
            .with_inner_size([760.0, 560.0])
            .with_title("RME 9652 TotalMix Wayland"),
        ..Default::default()
    };
    eframe::run_native(
        "rme9652-totalmix",
        options,
        Box::new(|_cc| Ok(Box::new(RmeTotalMixApp::new()))),
    )
}