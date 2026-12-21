use std::collections::VecDeque;
use std::time::{Duration, Instant};

use hyperdeck_core::config::{
    SmartLightMusicSyncConfig, normalize_hex_color, normalize_music_sync_mode,
};
use serde::{Deserialize, Serialize};

use super::dsp::AudioAnalysisFrame;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncOutputFrame {
    Rgb(u8, u8, u8),
    Brightness(u8),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MusicSyncSnapshot {
    pub active: bool,
    pub status: String,
    pub error: Option<String>,
    pub effective_delay_ms: u16,
    pub recommended_delay_ms: u32,
    pub output_transport: String,
    pub level: u8,
    pub beat: bool,
    pub config: SmartLightMusicSyncConfig,
}

impl MusicSyncSnapshot {
    pub fn from_config(config: SmartLightMusicSyncConfig) -> Self {
        Self {
            active: false,
            status: "off".to_string(),
            error: None,
            effective_delay_ms: config.delay_ms,
            recommended_delay_ms: 0,
            output_transport: "other".to_string(),
            level: 0,
            beat: false,
            config,
        }
    }
}

pub fn parse_rgb_hex(hex: &str) -> [u8; 3] {
    let norm = normalize_hex_color(hex).unwrap_or_else(|| "#ff2a6d".to_string());
    let s = norm.trim_start_matches('#');
    let r = u8::from_str_radix(&s[0..2], 16).unwrap_or(255);
    let g = u8::from_str_radix(&s[2..4], 16).unwrap_or(42);
    let b = u8::from_str_radix(&s[4..6], 16).unwrap_or(109);
    [r, g, b]
}

fn lerp_rgb(a: [u8; 3], b: [u8; 3], t: f32) -> [u8; 3] {
    let k = t.clamp(0.0, 1.0);
    [
        (a[0] as f32 + (b[0] as f32 - a[0] as f32) * k)
            .round()
            .clamp(0.0, 255.0) as u8,
        (a[1] as f32 + (b[1] as f32 - a[1] as f32) * k)
            .round()
            .clamp(0.0, 255.0) as u8,
        (a[2] as f32 + (b[2] as f32 - a[2] as f32) * k)
            .round()
            .clamp(0.0, 255.0) as u8,
    ]
}

fn scale_rgb(rgb: [u8; 3], brightness_pct: f32) -> (u8, u8, u8) {
    let scale = (brightness_pct.clamp(0.0, 100.0) / 100.0).clamp(0.0, 1.0);
    (
        (rgb[0] as f32 * scale).round().clamp(0.0, 255.0) as u8,
        (rgb[1] as f32 * scale).round().clamp(0.0, 255.0) as u8,
        (rgb[2] as f32 * scale).round().clamp(0.0, 255.0) as u8,
    )
}

pub struct MusicSyncEngine {
    config: SmartLightMusicSyncConfig,
    primary_rgb: [u8; 3],
    palette_rgb: Vec<[u8; 3]>,
    env_level: f32,
    env_bass: f32,
    env_mid: f32,
    env_treble: f32,
    beat_flash: f32,
    palette_idx: usize,
    prev_palette_rgb: [u8; 3],
    crossfade: f32,
    shimmer_phase: f32,
    delay_queue: VecDeque<(Instant, SyncOutputFrame)>,
    last_emitted: Option<SyncOutputFrame>,
    pub last_level_pct: u8,
    pub last_beat: bool,
}

impl MusicSyncEngine {
    pub fn new(config: SmartLightMusicSyncConfig) -> Self {
        let norm = SmartLightMusicSyncConfig::normalized(config);
        let primary_rgb = parse_rgb_hex(&norm.primary_color);
        let palette_rgb: Vec<[u8; 3]> = norm.palette.iter().map(|c| parse_rgb_hex(c)).collect();
        let first = palette_rgb.first().copied().unwrap_or(primary_rgb);
        Self {
            config: norm,
            primary_rgb,
            palette_rgb,
            env_level: 0.0,
            env_bass: 0.0,
            env_mid: 0.0,
            env_treble: 0.0,
            beat_flash: 0.0,
            palette_idx: 0,
            prev_palette_rgb: first,
            crossfade: 1.0,
            shimmer_phase: 0.0,
            delay_queue: VecDeque::with_capacity(64),
            last_emitted: None,
            last_level_pct: 0,
            last_beat: false,
        }
    }

    pub fn update_config(&mut self, next: SmartLightMusicSyncConfig) {
        let norm = SmartLightMusicSyncConfig::normalized(next);
        self.primary_rgb = parse_rgb_hex(&norm.primary_color);
        self.palette_rgb = norm.palette.iter().map(|c| parse_rgb_hex(c)).collect();
        if self.palette_idx >= self.palette_rgb.len() {
            self.palette_idx = 0;
        }
        self.config = norm;
        self.last_emitted = None;
    }

    pub fn reset_stream(&mut self) {
        self.env_level = 0.0;
        self.env_bass = 0.0;
        self.env_mid = 0.0;
        self.env_treble = 0.0;
        self.beat_flash = 0.0;
        self.shimmer_phase = 0.0;
        self.delay_queue.clear();
        self.last_emitted = None;
        self.last_level_pct = 0;
        self.last_beat = false;
    }

    pub fn step(
        &mut self,
        analysis: AudioAnalysisFrame,
        now: Instant,
        effective_delay_ms: u16,
    ) -> Option<SyncOutputFrame> {
        let sm = (self.config.smoothing.min(95) as f32) / 100.0;
        let attack = 0.72 - 0.45 * sm;
        let release = 0.42 - 0.34 * sm;

        let follow = |cur: f32, target: f32| -> f32 {
            let k = if target >= cur { attack } else { release };
            (cur + (target - cur) * k).clamp(0.0, 1.0)
        };

        let quiet = analysis.is_silent && self.config.auto_pause_silence;
        if quiet {
            self.env_level = follow(self.env_level, 0.0);
            self.env_bass = follow(self.env_bass, 0.0);
            self.env_mid = follow(self.env_mid, 0.0);
            self.env_treble = follow(self.env_treble, 0.0);
            self.beat_flash *= 0.65;
            self.last_beat = false;
        } else {
            let sens = (self.config.sensitivity.clamp(10, 200) as f32) / 100.0;
            self.env_level = follow(self.env_level, (analysis.level * sens).clamp(0.0, 1.0));
            self.env_bass = follow(self.env_bass, (analysis.bass * sens).clamp(0.0, 1.0));
            self.env_mid = follow(self.env_mid, (analysis.mid * sens).clamp(0.0, 1.0));
            self.env_treble = follow(self.env_treble, (analysis.treble * sens).clamp(0.0, 1.0));
            if analysis.beat {
                self.beat_flash = analysis.beat_strength.max(0.55);
                if !self.palette_rgb.is_empty() {
                    let cur_col = self.palette_rgb[self.palette_idx % self.palette_rgb.len()];
                    self.prev_palette_rgb = lerp_rgb(self.prev_palette_rgb, cur_col, self.crossfade);
                    self.palette_idx = (self.palette_idx + 1) % self.palette_rgb.len();
                    self.crossfade = 0.0;
                }
            } else {
                self.beat_flash *= 0.74 - 0.14 * sm;
            }
            self.last_beat = analysis.beat;
        }

        let fade_step = (0.38 - 0.28 * sm).max(0.08);
        self.crossfade = (self.crossfade + fade_step).min(1.0);
        self.shimmer_phase = (self.shimmer_phase + 0.35 + self.env_treble * 0.9 + self.env_mid * 0.4)
            % std::f32::consts::TAU;

        let punch = (self.config.beat_punch.min(100) as f32) / 100.0;
        let energy = (0.55 * self.env_bass + 0.30 * self.env_level + (0.2 + 0.55 * punch) * self.beat_flash)
            .clamp(0.0, 1.0);
        self.last_level_pct = (energy * 100.0).round().clamp(0.0, 100.0) as u8;

        let floor = self.config.floor_brightness.min(90) as f32;
        let max_b = self.config.max_brightness.clamp(10, 100).max(self.config.floor_brightness) as f32;
        let gamma = energy.powf(1.35);
        let bri_pct = (floor + (max_b - floor) * gamma).clamp(0.0, 100.0);

        let mode = normalize_music_sync_mode(&self.config.mode);
        let raw_frame = match mode.as_str() {
            "effectModulate" => SyncOutputFrame::Brightness(bri_pct.round() as u8),
            "pulse" => {
                let (r, g, b) = scale_rgb(self.primary_rgb, bri_pct);
                SyncOutputFrame::Rgb(r, g, b)
            }
            "singleDynamic" => {
                // Multi-layered dynamics anchored to the user's single primaryColor:
                // bass drives body swell, mid/treble add organic shimmer, and beats punch brightness + crisp highlight.
                let shimmer = if quiet {
                    0.0
                } else {
                    (0.5 + 0.5 * self.shimmer_phase.sin()) * (0.14 * self.env_mid + 0.24 * self.env_treble)
                };
                let dyn_energy = (0.55 * self.env_bass
                    + 0.25 * self.env_level
                    + shimmer
                    + (0.25 + 0.65 * punch) * self.beat_flash)
                    .clamp(0.0, 1.0);
                let dyn_bri = (floor + (max_b - floor) * dyn_energy.powf(1.25)).clamp(0.0, 100.0);
                let highlight = (self.beat_flash * punch * 0.42 + self.env_treble * punch * 0.14).clamp(0.0, 0.48);
                let tinted = lerp_rgb(self.primary_rgb, [255, 255, 255], highlight);
                let (r, g, b) = scale_rgb(tinted, dyn_bri);
                SyncOutputFrame::Rgb(r, g, b)
            }
            "singleFlash" => {
                // Low ambient base with snappy transient flashes on beats/drops
                let flash_energy = (0.15 * self.env_bass + (0.45 + 0.55 * punch) * self.beat_flash)
                    .clamp(0.0, 1.0);
                let flash_bri = (floor + (max_b - floor) * flash_energy.powf(1.1)).clamp(0.0, 100.0);
                let highlight = (self.beat_flash * punch * 0.35).clamp(0.0, 0.35);
                let tinted = lerp_rgb(self.primary_rgb, [255, 255, 255], highlight);
                let (r, g, b) = scale_rgb(tinted, flash_bri);
                SyncOutputFrame::Rgb(r, g, b)
            }
            "beatCycle" => {
                let target = self
                    .palette_rgb
                    .get(self.palette_idx)
                    .copied()
                    .unwrap_or(self.primary_rgb);
                let col = lerp_rgb(self.prev_palette_rgb, target, self.crossfade);
                let (r, g, b) = scale_rgb(col, bri_pct);
                SyncOutputFrame::Rgb(r, g, b)
            }
            "frequencyBlend" => {
                let c0 = self.palette_rgb.first().copied().unwrap_or(self.primary_rgb);
                let c2 = self.palette_rgb.get(2).copied().or_else(|| self.palette_rgb.get(1).copied()).unwrap_or([255, 255, 255]);
                let c1 = self
                    .palette_rgb
                    .get(1)
                    .copied()
                    .unwrap_or_else(|| lerp_rgb(c0, c2, 0.5));
                let wb = self.env_bass + 0.04;
                let wm = self.env_mid + 0.04;
                let wt = self.env_treble + 0.04;
                let sum = wb + wm + wt;
                let r = ((c0[0] as f32 * wb + c1[0] as f32 * wm + c2[0] as f32 * wt) / sum)
                    .round()
                    .clamp(0.0, 255.0) as u8;
                let g = ((c0[1] as f32 * wb + c1[1] as f32 * wm + c2[1] as f32 * wt) / sum)
                    .round()
                    .clamp(0.0, 255.0) as u8;
                let b = ((c0[2] as f32 * wb + c1[2] as f32 * wm + c2[2] as f32 * wt) / sum)
                    .round()
                    .clamp(0.0, 255.0) as u8;
                let (sr, sg, sb) = scale_rgb([r, g, b], bri_pct);
                SyncOutputFrame::Rgb(sr, sg, sb)
            }
            "energyShift" => {
                let col = if self.palette_rgb.len() <= 1 {
                    self.palette_rgb.first().copied().unwrap_or(self.primary_rgb)
                } else {
                    let pos = energy * ((self.palette_rgb.len() - 1) as f32);
                    let idx = (pos.floor() as usize).min(self.palette_rgb.len() - 2);
                    let frac = pos - (idx as f32);
                    lerp_rgb(self.palette_rgb[idx], self.palette_rgb[idx + 1], frac)
                };
                let (r, g, b) = scale_rgb(col, bri_pct);
                SyncOutputFrame::Rgb(r, g, b)
            }
            _ => {
                let (r, g, b) = scale_rgb(self.primary_rgb, bri_pct);
                SyncOutputFrame::Rgb(r, g, b)
            }
        };

        let out_frame = if effective_delay_ms == 0 {
            self.delay_queue.clear();
            Some(raw_frame)
        } else {
            if self.delay_queue.len() >= 64 {
                self.delay_queue.pop_front();
            }
            let due = now + Duration::from_millis(effective_delay_ms as u64);
            self.delay_queue.push_back((due, raw_frame));
            let mut ready = None;
            while let Some((t, _)) = self.delay_queue.front() {
                if *t <= now {
                    ready = self.delay_queue.pop_front().map(|(_, f)| f);
                } else {
                    break;
                }
            }
            ready
        }?;

        if self.last_emitted == Some(out_frame) {
            None
        } else {
            self.last_emitted = Some(out_frame);
            Some(out_frame)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn beat_cycle_steps_through_user_palette_and_respects_delay() {
        let cfg = SmartLightMusicSyncConfig {
            mode: "beatCycle".to_string(),
            palette: vec!["#ff0000".to_string(), "#00ff00".to_string(), "#0000ff".to_string()],
            floor_brightness: 20,
            max_brightness: 100,
            smoothing: 0,
            ..Default::default()
        };
        let mut eng = MusicSyncEngine::new(cfg);
        let t0 = Instant::now();

        // With 150ms delay, frame at t0 is queued and not emitted immediately
        let a_beat = AudioAnalysisFrame {
            rms: 0.4,
            level: 0.8,
            bass: 0.9,
            mid: 0.4,
            treble: 0.2,
            beat: true,
            beat_strength: 1.0,
            is_silent: false,
        };
        assert!(eng.step(a_beat, t0, 150).is_none());
        assert!(eng.step(a_beat, t0 + Duration::from_millis(80), 150).is_none());
        let emitted = eng.step(a_beat, t0 + Duration::from_millis(160), 150);
        assert!(matches!(emitted, Some(SyncOutputFrame::Rgb(_, _, _))));
    }

    #[test]
    fn pulse_respects_floor_brightness_during_silence() {
        let cfg = SmartLightMusicSyncConfig {
            mode: "pulse".to_string(),
            primary_color: "#ff0000".to_string(),
            floor_brightness: 20,
            max_brightness: 100,
            smoothing: 0,
            auto_pause_silence: true,
            ..Default::default()
        };
        let mut eng = MusicSyncEngine::new(cfg);
        let t0 = Instant::now();
        let silent = AudioAnalysisFrame {
            is_silent: true,
            ..Default::default()
        };
        let mut last = None;
        for i in 0..10 {
            if let Some(f) = eng.step(silent, t0 + Duration::from_millis(i * 33), 0) {
                last = Some(f);
            }
        }
        assert_eq!(last, Some(SyncOutputFrame::Rgb(51, 0, 0)));
    }

    #[test]
    fn single_dynamic_keeps_primary_hue_with_punch_and_shimmer() {
        let cfg = SmartLightMusicSyncConfig {
            mode: "singleDynamic".to_string(),
            primary_color: "#0066ff".to_string(),
            floor_brightness: 10,
            max_brightness: 100,
            beat_punch: 80,
            smoothing: 0,
            ..Default::default()
        };
        let mut eng = MusicSyncEngine::new(cfg);
        let t0 = Instant::now();
        let hit = AudioAnalysisFrame {
            rms: 0.5,
            level: 0.8,
            bass: 0.85,
            mid: 0.6,
            treble: 0.7,
            beat: true,
            beat_strength: 0.9,
            is_silent: false,
        };
        let frame = eng.step(hit, t0, 0).unwrap();
        match frame {
            SyncOutputFrame::Rgb(r, g, b) => {
                assert!(b > g && g > r, "expected blue-dominant dynamic tint, got ({r}, {g}, {b})");
                assert!(b >= 180);
            }
            other => panic!("expected RGB frame, got {other:?}"),
        }
    }
}
