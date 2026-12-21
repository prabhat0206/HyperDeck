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

pub fn rgb_to_hsl(rgb: [u8; 3]) -> (f32, f32, f32) {
    let r = (rgb[0] as f32) / 255.0;
    let g = (rgb[1] as f32) / 255.0;
    let b = (rgb[2] as f32) / 255.0;
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = 0.5 * (max + min);
    let d = max - min;
    if d < 1e-6 {
        return (0.0, 0.0, l);
    }
    let s = if l > 0.5 {
        d / (2.0 - max - min)
    } else {
        d / (max + min)
    };
    let mut h = if (max - r).abs() < 1e-6 {
        (g - b) / d + if g < b { 6.0 } else { 0.0 }
    } else if (max - g).abs() < 1e-6 {
        (b - r) / d + 2.0
    } else {
        (r - g) / d + 4.0
    };
    h = (h * 60.0).rem_euclid(360.0);
    (h, s.clamp(0.0, 1.0), l.clamp(0.0, 1.0))
}

pub fn hsl_to_rgb(h_deg: f32, s: f32, l: f32) -> [u8; 3] {
    let s = s.clamp(0.0, 1.0);
    let l = l.clamp(0.0, 1.0);
    if s < 1e-6 {
        let v = (l * 255.0).round().clamp(0.0, 255.0) as u8;
        return [v, v, v];
    }
    let h = h_deg.rem_euclid(360.0) / 360.0;
    let q = if l < 0.5 {
        l * (1.0 + s)
    } else {
        l + s - l * s
    };
    let p = 2.0 * l - q;
    let hue_ch = |t: f32| -> f32 {
        let t = t.rem_euclid(1.0);
        if t < 1.0 / 6.0 {
            p + (q - p) * 6.0 * t
        } else if t < 0.5 {
            q
        } else if t < 2.0 / 3.0 {
            p + (q - p) * (2.0 / 3.0 - t) * 6.0
        } else {
            p
        }
    };
    [
        (hue_ch(h + 1.0 / 3.0) * 255.0).round().clamp(0.0, 255.0) as u8,
        (hue_ch(h) * 255.0).round().clamp(0.0, 255.0) as u8,
        (hue_ch(h - 1.0 / 3.0) * 255.0).round().clamp(0.0, 255.0) as u8,
    ]
}

pub fn shift_hsl(rgb: [u8; 3], hue_delta_deg: f32, sat_scale: f32, light_lift: f32) -> [u8; 3] {
    let (h, s, l) = rgb_to_hsl(rgb);
    if s < 0.06 {
        // Preserve near-neutral whites/grays without inventing spurious hue tint.
        let l2 = (l + (1.0 - l) * light_lift.clamp(0.0, 1.0)).clamp(0.0, 1.0);
        return hsl_to_rgb(h, s, l2);
    }
    let h2 = (h + hue_delta_deg).rem_euclid(360.0);
    let s2 = (s * sat_scale).clamp(0.0, 1.0);
    let l2 = (l + (0.92 - l).max(0.0) * light_lift.clamp(0.0, 1.0)).clamp(0.0, 1.0);
    hsl_to_rgb(h2, s2, l2)
}

/// 2-stage ADSR audio envelope:
/// - Fast Attack snaps to peaks and beat transients
/// - Decay settles peak punch swiftly toward the rolling Sustain body
/// - Release glides cleanly down to 0 during silence/breakdowns
#[derive(Debug, Clone, Copy, Default)]
pub struct AdsrEnvelope {
    pub peak: f32,
    pub sustain: f32,
    pub baseline: f32,
    decay_hold: u8,
}

impl AdsrEnvelope {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn step(
        &mut self,
        target: f32,
        beat: bool,
        beat_strength: f32,
        punch: f32,
        smoothing_pct: u8,
        quiet: bool,
    ) -> f32 {
        let sm = (smoothing_pct.min(95) as f32) / 100.0;
        let attack = 0.86 - 0.42 * sm;
        let sustain_up = 0.48 - 0.28 * sm;
        let decay = 0.36 - 0.22 * sm;
        let release = 0.48 - 0.38 * sm;

        if quiet {
            self.decay_hold = 0;
            self.peak = (self.peak * (1.0 - release)).clamp(0.0, 1.0);
            self.sustain = (self.sustain * (1.0 - release)).clamp(0.0, 1.0);
            self.baseline = (self.baseline * 0.96).clamp(0.0, 1.0);
            return self.peak.max(self.sustain);
        }

        let target = target.clamp(0.0, 1.0);
        // Slow ~4s rolling baseline for drop contrast
        self.baseline = (self.baseline * 0.975 + target * 0.025).clamp(0.0, 1.0);

        if target >= self.sustain {
            self.sustain += (target - self.sustain) * sustain_up;
        } else {
            self.sustain += (target - self.sustain) * (release * 0.65);
        }

        let transient = if beat {
            (target + (0.20 + 0.55 * punch) * beat_strength.max(0.45)).clamp(0.0, 1.0)
        } else {
            target
        };

        if beat || transient >= self.peak {
            if beat {
                self.decay_hold = 2; // Hold crisp attack peak briefly (~66ms) before decay
            }
            self.peak += (transient - self.peak) * attack;
        } else if self.decay_hold > 0 {
            self.decay_hold -= 1;
        } else {
            // Decay swiftly toward sustain floor, then release smoothly with sustain
            let floor = self.sustain.min(self.peak);
            self.peak += (floor - self.peak) * decay;
        }

        // Subtle lift when energy surges above rolling 4s baseline (buildup -> drop contrast)
        let contrast = ((target - self.baseline).max(0.0) * 0.22 * punch).clamp(0.0, 0.18);
        (self.peak.max(self.sustain) + contrast).clamp(0.0, 1.0)
    }
}

pub struct MusicSyncEngine {
    config: SmartLightMusicSyncConfig,
    primary_rgb: [u8; 3],
    palette_rgb: Vec<[u8; 3]>,
    adsr: AdsrEnvelope,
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
            adsr: AdsrEnvelope::default(),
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
        self.adsr.reset();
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
        let attack = 0.78 - 0.45 * sm;
        let release = 0.48 - 0.36 * sm;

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
            self.beat_flash *= 0.55;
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
                self.beat_flash *= 0.72 - 0.14 * sm;
            }
            self.last_beat = analysis.beat;
        }

        let fade_step = (0.38 - 0.28 * sm).max(0.08);
        self.crossfade = (self.crossfade + fade_step).min(1.0);
        self.shimmer_phase = (self.shimmer_phase + 0.35 + self.env_treble * 0.9 + self.env_mid * 0.4)
            % std::f32::consts::TAU;

        let punch = (self.config.beat_punch.min(100) as f32) / 100.0;
        let raw_target = (0.62 * self.env_bass + 0.38 * self.env_level).clamp(0.0, 1.0);
        let energy = self.adsr.step(
            raw_target,
            !quiet && analysis.beat,
            analysis.beat_strength,
            punch,
            self.config.smoothing,
            quiet,
        );
        self.last_level_pct = (energy * 100.0).round().clamp(0.0, 100.0) as u8;

        let floor = self.config.floor_brightness.min(90) as f32;
        let max_b = self.config.max_brightness.clamp(10, 100).max(self.config.floor_brightness) as f32;
        let gamma = energy.powf(1.35);
        let bri_pct = (floor + (max_b - floor) * gamma).clamp(0.0, 100.0);

        // Organic HSL hue-shift modulation tied to spectral balance & shimmer phase
        let hue_drift = if quiet {
            0.0
        } else {
            self.shimmer_phase.sin() * (5.0 + 7.0 * self.env_treble)
                + (self.env_mid - self.env_bass) * 9.0
        };
        let sat_boost = if quiet {
            1.0
        } else {
            1.0 + 0.12 * self.env_mid
        };

        let mode = normalize_music_sync_mode(&self.config.mode);
        let raw_frame = match mode.as_str() {
            "effectModulate" => SyncOutputFrame::Brightness(bri_pct.round() as u8),
            "pulse" => {
                let shifted = shift_hsl(self.primary_rgb, hue_drift * 0.45, sat_boost, 0.0);
                let (r, g, b) = scale_rgb(shifted, bri_pct);
                SyncOutputFrame::Rgb(r, g, b)
            }
            "singleDynamic" => {
                // Multi-layered ADSR + HSL dynamics anchored to the user's single primaryColor:
                // ADSR body swell + mid/treble shimmer + HSL hue drift + beat highlight lift.
                let shimmer = if quiet {
                    0.0
                } else {
                    (0.5 + 0.5 * self.shimmer_phase.sin()) * (0.14 * self.env_mid + 0.24 * self.env_treble)
                };
                let dyn_energy = (energy + shimmer * 0.45).clamp(0.0, 1.0);
                let dyn_bri = (floor + (max_b - floor) * dyn_energy.powf(1.25)).clamp(0.0, 100.0);
                let highlight = (self.beat_flash * punch * 0.36 + self.env_treble * punch * 0.12)
                    .clamp(0.0, 0.44);
                let shifted = shift_hsl(
                    self.primary_rgb,
                    hue_drift * (0.7 + 0.5 * punch),
                    sat_boost,
                    highlight,
                );
                let (r, g, b) = scale_rgb(shifted, dyn_bri);
                SyncOutputFrame::Rgb(r, g, b)
            }
            "singleFlash" => {
                // Low ambient base with snappy ADSR transient flashes on beats/drops
                let transient = (self.adsr.peak - self.adsr.sustain * 0.5).max(0.0);
                let flash_energy = (0.12 * self.env_bass + (0.45 + 0.55 * punch) * self.beat_flash.max(transient))
                    .clamp(0.0, 1.0);
                let flash_bri = (floor + (max_b - floor) * flash_energy.powf(1.1)).clamp(0.0, 100.0);
                let highlight = (self.beat_flash * punch * 0.35).clamp(0.0, 0.35);
                let shifted = shift_hsl(self.primary_rgb, hue_drift * 0.35, sat_boost, highlight);
                let (r, g, b) = scale_rgb(shifted, flash_bri);
                SyncOutputFrame::Rgb(r, g, b)
            }
            "beatCycle" => {
                let target = self
                    .palette_rgb
                    .get(self.palette_idx)
                    .copied()
                    .unwrap_or(self.primary_rgb);
                let col = lerp_rgb(self.prev_palette_rgb, target, self.crossfade);
                let shifted = shift_hsl(col, hue_drift * 0.55, sat_boost, self.beat_flash * punch * 0.14);
                let (r, g, b) = scale_rgb(shifted, bri_pct);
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
                let shifted = shift_hsl([r, g, b], hue_drift * 0.4, sat_boost, 0.0);
                let (sr, sg, sb) = scale_rgb(shifted, bri_pct);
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
                let shifted = shift_hsl(col, hue_drift * 0.5, sat_boost, self.beat_flash * punch * 0.12);
                let (r, g, b) = scale_rgb(shifted, bri_pct);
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

    #[test]
    fn hsl_round_trip_and_hue_shift_preserve_neutral_white() {
        for sample in [[255, 42, 109], [0, 180, 255], [250, 200, 30], [20, 220, 90]] {
            let (h, s, l) = rgb_to_hsl(sample);
            let back = hsl_to_rgb(h, s, l);
            assert!(
                sample.iter().zip(back.iter()).all(|(&a, &b)| a.abs_diff(b) <= 1),
                "round-trip drift for {sample:?}: got {back:?}"
            );
        }
        // Neutral white keeps zero saturation without drifting into a color tint
        let shifted_white = shift_hsl([255, 255, 255], 45.0, 1.2, 0.2);
        assert_eq!(shifted_white, [255, 255, 255]);

        // Pure blue shifted +15 deg stays blue-dominant
        let shifted_blue = shift_hsl([0, 102, 255], 15.0, 1.0, 0.0);
        assert!(shifted_blue[2] > shifted_blue[1] && shifted_blue[2] > shifted_blue[0]);
    }

    #[test]
    fn adsr_envelope_snaps_on_beat_then_decays_to_sustain_and_releases() {
        let mut adsr = AdsrEnvelope::default();
        // Attack on beat
        let attack_val = adsr.step(0.4, true, 0.9, 0.8, 30, false);
        assert!(attack_val > 0.55, "expected snappy beat attack, got {attack_val}");
        // After hold & decay ticks at lower target, peak decays toward sustain
        let mut val = attack_val;
        for _ in 0..8 {
            val = adsr.step(0.35, false, 0.0, 0.8, 30, false);
        }
        assert!(val < attack_val && val >= 0.30, "expected decay toward sustain, got {val}");
        // Quiet release drops cleanly near zero
        for _ in 0..16 {
            val = adsr.step(0.0, false, 0.0, 0.8, 30, true);
        }
        assert!(val < 0.02, "expected release tail near zero, got {val}");
    }
}
