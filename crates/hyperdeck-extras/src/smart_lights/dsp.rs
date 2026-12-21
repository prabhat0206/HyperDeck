use std::collections::VecDeque;
use std::f32::consts::PI;

pub const FFT_SIZE: usize = 1024;
const FLUX_HISTORY_LEN: usize = 24;
const BEAT_COOLDOWN_MS: u64 = 135;
const SILENCE_RMS_THRESHOLD: f32 = 0.0008;
const SILENCE_HOLD_MS: u64 = 1200;

#[derive(Debug, Clone, Copy, Default)]
pub struct AudioAnalysisFrame {
    pub rms: f32,
    pub level: f32,
    pub bass: f32,
    pub mid: f32,
    pub treble: f32,
    pub beat: bool,
    pub beat_strength: f32,
    pub is_silent: bool,
}

#[derive(Debug, Clone, Copy)]
struct Complex {
    re: f32,
    im: f32,
}

impl Complex {
    #[inline]
    fn norm_sq(self) -> f32 {
        self.re * self.re + self.im * self.im
    }

    #[inline]
    fn norm(self) -> f32 {
        self.norm_sq().sqrt()
    }
}

fn radix2_fft(buf: &mut [Complex; FFT_SIZE]) {
    let n = FFT_SIZE;
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while (j & bit) != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            buf.swap(i, j);
        }
    }

    let mut len = 2usize;
    while len <= n {
        let half = len >> 1;
        let ang = -2.0 * PI / (len as f32);
        let wlen = Complex {
            re: ang.cos(),
            im: ang.sin(),
        };
        for start in (0..n).step_by(len) {
            let mut w = Complex { re: 1.0, im: 0.0 };
            for k in 0..half {
                let u = buf[start + k];
                let v_raw = buf[start + k + half];
                let v = Complex {
                    re: v_raw.re * w.re - v_raw.im * w.im,
                    im: v_raw.re * w.im + v_raw.im * w.re,
                };
                buf[start + k] = Complex {
                    re: u.re + v.re,
                    im: u.im + v.im,
                };
                buf[start + k + half] = Complex {
                    re: u.re - v.re,
                    im: u.im - v.im,
                };
                w = Complex {
                    re: w.re * wlen.re - w.im * wlen.im,
                    im: w.re * wlen.im + w.im * wlen.re,
                };
            }
        }
        len <<= 1;
    }
}

pub struct AudioDspAnalyzer {
    window: [f32; FFT_SIZE],
    ring: [f32; FFT_SIZE],
    filled: usize,
    prev_mags: [f32; FFT_SIZE / 2],
    flux_history: VecDeque<f32>,
    agc_ref: f32,
    elapsed_ms: u64,
    last_beat_ms: u64,
    silent_ms: u64,
}

impl Default for AudioDspAnalyzer {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioDspAnalyzer {
    pub fn new() -> Self {
        let mut window = [0.0f32; FFT_SIZE];
        for (i, w) in window.iter_mut().enumerate() {
            *w = 0.5 * (1.0 - (2.0 * PI * (i as f32) / ((FFT_SIZE - 1) as f32)).cos());
        }
        Self {
            window,
            ring: [0.0; FFT_SIZE],
            filled: 0,
            prev_mags: [0.0; FFT_SIZE / 2],
            flux_history: VecDeque::with_capacity(FLUX_HISTORY_LEN + 1),
            agc_ref: 0.05,
            elapsed_ms: 0,
            last_beat_ms: 0,
            silent_ms: SILENCE_HOLD_MS,
        }
    }

    pub fn reset(&mut self) {
        self.ring.fill(0.0);
        self.filled = 0;
        self.prev_mags.fill(0.0);
        self.flux_history.clear();
        self.agc_ref = 0.05;
        self.silent_ms = SILENCE_HOLD_MS;
    }

    pub fn feed_samples(
        &mut self,
        samples: &[f32],
        sample_rate_hz: u32,
        sensitivity_pct: u8,
        tick_fallback_ms: u64,
    ) -> AudioAnalysisFrame {
        self.feed_samples_with_sens(
            samples,
            sample_rate_hz,
            sensitivity_pct,
            sensitivity_pct,
            tick_fallback_ms,
        )
    }

    pub fn feed_samples_with_sens(
        &mut self,
        samples: &[f32],
        sample_rate_hz: u32,
        level_sensitivity_pct: u8,
        beat_sensitivity_pct: u8,
        tick_fallback_ms: u64,
    ) -> AudioAnalysisFrame {
        let sr = sample_rate_hz.clamp(8_000, 192_000) as f32;
        if samples.is_empty() {
            self.elapsed_ms = self.elapsed_ms.saturating_add(tick_fallback_ms);
            self.silent_ms = self.silent_ms.saturating_add(tick_fallback_ms);
            return AudioAnalysisFrame {
                is_silent: self.silent_ms >= SILENCE_HOLD_MS,
                ..Default::default()
            };
        }

        let dt_ms = (((samples.len() as f64) * 1000.0) / (sr as f64))
            .round()
            .max(1.0) as u64;
        self.elapsed_ms = self.elapsed_ms.saturating_add(dt_ms);

        if samples.len() >= FFT_SIZE {
            self.ring
                .copy_from_slice(&samples[samples.len() - FFT_SIZE..]);
            self.filled = FFT_SIZE;
        } else {
            let n = samples.len();
            let keep = FFT_SIZE - n;
            self.ring.copy_within(n.., 0);
            self.ring[keep..].copy_from_slice(samples);
            self.filled = (self.filled + n).min(FFT_SIZE);
        }

        // Time-domain RMS over the active window
        let mut sum_sq = 0.0f32;
        for &s in &self.ring {
            sum_sq += s * s;
        }
        let rms = (sum_sq / (FFT_SIZE as f32)).sqrt();
        if rms < SILENCE_RMS_THRESHOLD {
            self.silent_ms = self.silent_ms.saturating_add(dt_ms);
        } else {
            self.silent_ms = 0;
        }
        let is_silent = self.silent_ms >= SILENCE_HOLD_MS;

        if self.filled < FFT_SIZE / 2 || rms < 1e-6 {
            self.prev_mags.fill(0.0);
            if self.flux_history.len() >= FLUX_HISTORY_LEN {
                self.flux_history.pop_front();
            }
            self.flux_history.push_back(0.0);
            return AudioAnalysisFrame {
                rms,
                is_silent,
                ..Default::default()
            };
        }

        let mut fft_buf = [Complex { re: 0.0, im: 0.0 }; FFT_SIZE];
        for (dst, (&sample, &win)) in fft_buf
            .iter_mut()
            .zip(self.ring.iter().zip(self.window.iter()))
        {
            dst.re = sample * win;
        }
        radix2_fft(&mut fft_buf);

        let bin_hz = sr / (FFT_SIZE as f32);
        let half = FFT_SIZE / 2;
        let bass_lo = (20.0 / bin_hz).floor().max(1.0) as usize;
        let bass_hi = (160.0 / bin_hz).ceil().max((bass_lo + 1) as f32) as usize;
        let mid_hi = (2000.0 / bin_hz).ceil().max((bass_hi + 1) as f32) as usize;
        let treble_hi = (12000.0 / bin_hz)
            .ceil()
            .min((half - 1) as f32)
            .max((mid_hi + 1) as f32) as usize;

        let norm_scale = 2.0 / (FFT_SIZE as f32);
        let mut bass_acc = 0.0f32;
        let mut bass_cnt = 0usize;
        let mut mid_acc = 0.0f32;
        let mut mid_cnt = 0usize;
        let mut treble_acc = 0.0f32;
        let mut treble_cnt = 0usize;
        let mut flux = 0.0f32;

        let end_k = treble_hi.min(half - 1);
        for ((k, prev_mag), c_val) in self
            .prev_mags
            .iter_mut()
            .enumerate()
            .zip(fft_buf.iter())
            .take(end_k + 1)
            .skip(1)
        {
            let mag = c_val.norm() * norm_scale;
            if k <= mid_hi {
                let diff = (mag - *prev_mag).max(0.0);
                let weight = if k <= bass_hi { 1.8 } else { 1.0 };
                flux += diff * weight;
            }
            *prev_mag = mag;

            if (bass_lo..=bass_hi).contains(&k) {
                bass_acc += mag * mag;
                bass_cnt += 1;
            } else if k > bass_hi && k <= mid_hi {
                mid_acc += mag * mag;
                mid_cnt += 1;
            } else if k > mid_hi {
                treble_acc += mag * mag;
                treble_cnt += 1;
            }
        }

        let bass_raw = if bass_cnt > 0 {
            (bass_acc / (bass_cnt as f32)).sqrt()
        } else {
            0.0
        };
        let mid_raw = if mid_cnt > 0 {
            (mid_acc / (mid_cnt as f32)).sqrt()
        } else {
            0.0
        };
        let treble_raw = if treble_cnt > 0 {
            (treble_acc / (treble_cnt as f32)).sqrt()
        } else {
            0.0
        };

        // Adaptive AGC reference with noise floor so near-silence doesn't boost hiss.
        let instant_peak = rms.max(bass_raw * 0.9).max(mid_raw * 0.9);
        if instant_peak > self.agc_ref {
            self.agc_ref = self.agc_ref * 0.72 + instant_peak * 0.28;
        } else {
            self.agc_ref = (self.agc_ref * 0.992 + instant_peak * 0.008).max(0.003);
        }

        let sens = (level_sensitivity_pct.clamp(10, 200) as f32) / 100.0;
        let beat_sens = (beat_sensitivity_pct.clamp(10, 200) as f32) / 100.0;
        let denom = self.agc_ref.max(0.003);
        let compress = |v: f32| -> f32 {
            let scaled = (v / denom) * sens;
            (1.0 - (-1.85 * scaled).exp()).clamp(0.0, 1.0)
        };

        let level = compress(rms * 1.15);
        let bass = compress(bass_raw * 1.35);
        let mid = compress(mid_raw * 2.1);
        let treble = compress(treble_raw * 3.8);

        let norm_flux = flux / denom;
        let mean_flux = if self.flux_history.is_empty() {
            0.0
        } else {
            self.flux_history.iter().sum::<f32>() / (self.flux_history.len() as f32)
        };
        let var_flux = if self.flux_history.len() > 2 {
            self.flux_history
                .iter()
                .map(|&v| {
                    let d = v - mean_flux;
                    d * d
                })
                .sum::<f32>()
                / (self.flux_history.len() as f32)
        } else {
            0.0
        };
        let std_flux = var_flux.sqrt();
        let std_k = (1.35 / beat_sens.sqrt()).clamp(0.85, 1.9);
        let flux_thresh = (mean_flux + std_k * std_flux).max(0.22 / beat_sens.max(0.5));
        let cooled = self.elapsed_ms.saturating_sub(self.last_beat_ms) >= BEAT_COOLDOWN_MS;
        let beat = !is_silent && cooled && self.flux_history.len() >= 3 && norm_flux > flux_thresh;
        let beat_strength = if beat {
            self.last_beat_ms = self.elapsed_ms;
            ((norm_flux / flux_thresh.max(1e-5)) - 0.7).clamp(0.35, 1.0)
        } else {
            0.0
        };

        if self.flux_history.len() >= FLUX_HISTORY_LEN {
            self.flux_history.pop_front();
        }
        self.flux_history.push_back(norm_flux);

        AudioAnalysisFrame {
            rms,
            level,
            bass,
            mid,
            treble,
            beat,
            beat_strength,
            is_silent,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine_wave(freq_hz: f32, sample_rate: f32, len: usize, amp: f32) -> Vec<f32> {
        (0..len)
            .map(|i| amp * (2.0 * PI * freq_hz * (i as f32) / sample_rate).sin())
            .collect()
    }

    #[test]
    fn separates_bass_mid_and_treble_energy() {
        let sr = 48_000u32;
        let mut bass_dsp = AudioDspAnalyzer::new();
        let bass_sig = sine_wave(80.0, sr as f32, 2048, 0.5);
        let f_bass = bass_dsp.feed_samples(&bass_sig, sr, 100, 33);
        assert!(f_bass.bass > f_bass.mid && f_bass.bass > f_bass.treble, "{f_bass:?}");

        let mut mid_dsp = AudioDspAnalyzer::new();
        let mid_sig = sine_wave(800.0, sr as f32, 2048, 0.5);
        let f_mid = mid_dsp.feed_samples(&mid_sig, sr, 100, 33);
        assert!(f_mid.mid > f_mid.bass && f_mid.mid > f_mid.treble, "{f_mid:?}");

        let mut high_dsp = AudioDspAnalyzer::new();
        let high_sig = sine_wave(6000.0, sr as f32, 2048, 0.5);
        let f_high = high_dsp.feed_samples(&high_sig, sr, 100, 33);
        assert!(f_high.treble > f_high.bass && f_high.treble > f_high.mid, "{f_high:?}");
    }

    #[test]
    fn detects_beat_onset_and_respects_silence_gate() {
        let sr = 48_000u32;
        let mut dsp = AudioDspAnalyzer::new();
        let quiet = vec![0.0f32; 1024];
        for _ in 0..8 {
            let f = dsp.feed_samples(&quiet, sr, 100, 22);
            assert!(!f.beat);
        }
        // Sudden kick transient
        let kick = sine_wave(75.0, sr as f32, 1024, 0.8);
        let f_kick = dsp.feed_samples(&kick, sr, 100, 22);
        assert!(f_kick.beat, "expected beat onset on sudden kick: {f_kick:?}");
        assert!(!f_kick.is_silent);

        // Sustained silence triggers silence gate
        for _ in 0..65 {
            let _ = dsp.feed_samples(&[], sr, 100, 25);
        }
        let f_silent = dsp.feed_samples(&[], sr, 100, 25);
        assert!(f_silent.is_silent);
    }

    #[test]
    fn detects_beats_at_low_streaming_volume() {
        let sr = 44_100u32;
        let mut dsp = AudioDspAnalyzer::new();
        let bed = sine_wave(330.0, sr as f32, 1024, 0.018);
        for _ in 0..8 {
            let f = dsp.feed_samples_with_sens(&bed, sr, 100, 100, 33);
            assert!(!f.is_silent);
        }
        let mut kick_plus_bed = bed.clone();
        let kick = sine_wave(72.0, sr as f32, 1024, 0.024);
        for (dst, k) in kick_plus_bed.iter_mut().zip(kick.iter()) {
            *dst += k;
        }
        let f_kick = dsp.feed_samples_with_sens(&kick_plus_bed, sr, 100, 100, 33);
        assert!(f_kick.beat, "expected scale-invariant beat at quiet level: {f_kick:?}");
    }
}
