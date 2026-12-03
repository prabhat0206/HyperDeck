#![cfg(target_os = "macos")]

use crate::audio::{default_output_device, list_virtual_or_output_devices};
use crate::sys_ffi::{
    AudioBufferList, AudioDeviceCreateIOProcID, AudioDeviceDestroyIOProcID, AudioDeviceIOProcID,
    AudioDeviceStart, AudioDeviceStop, AudioObjectGetPropertyData, AudioObjectPropertyAddress,
    AudioStreamBasicDescription,
};
use std::collections::VecDeque;
use std::ffi::c_void;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const OUTPUT: u32 = 0x6f75_7470; // 'outp'
const STREAM_FORMAT: u32 = 0x7366_6d74; // 'sfmt'
const NOMINAL_RATE: u32 = 0x6e73_7274; // 'nsrt'
const FORMAT_LPCM: u32 = 0x6c70_636d; // 'lpcm'
const FLAG_FLOAT: u32 = 1 << 0;

struct RingState {
    samples: VecDeque<f32>,
    max_samples: usize,
    dst_rate: u32,
    underruns: u64,
    dropped_samples: u64,
    had_audio: bool,
}

struct CallbackBox {
    ring: Arc<Mutex<RingState>>,
    muted: Arc<AtomicBool>,
}

pub struct MacPcmPlayer {
    device_id: u32,
    device_name: String,
    io_proc_id: AudioDeviceIOProcID,
    ring: Arc<Mutex<RingState>>,
    muted: Arc<AtomicBool>,
    raw_cb_ptr: *mut CallbackBox,
    stopped: AtomicBool,
}

unsafe impl Send for MacPcmPlayer {}
unsafe impl Sync for MacPcmPlayer {}

extern "C" fn io_proc(
    _in_device: u32,
    _in_now: *const c_void,
    _in_input_data: *const AudioBufferList,
    _in_input_time: *const c_void,
    out_output_data: *mut AudioBufferList,
    _in_output_time: *const c_void,
    in_client_data: *mut c_void,
) -> i32 {
    if out_output_data.is_null() || in_client_data.is_null() {
        return 0;
    }
    let cb = unsafe { &*(in_client_data as *const CallbackBox) };
    let list = unsafe { &mut *out_output_data };
    let num_bufs = list.m_number_buffers as usize;
    if num_bufs == 0 {
        return 0;
    }
    let bufs = unsafe { std::slice::from_raw_parts_mut(list.m_buffers.as_mut_ptr(), num_bufs) };
    let muted = cb.muted.load(Ordering::Acquire);

    if muted {
        if let Ok(mut g) = cb.ring.try_lock() {
            let frames = first_buffer_frames(&bufs[0]);
            for _ in 0..frames {
                if g.samples.pop_front().is_none() {
                    break;
                }
            }
        }
        zero_buffers(bufs);
        return 0;
    }

    let Ok(mut g) = cb.ring.try_lock() else {
        zero_buffers(bufs);
        return 0;
    };

    let frames = first_buffer_frames(&bufs[0]);
    if frames == 0 {
        return 0;
    }

    let mut underran_now = false;
    for frame in 0..frames {
        let s = match g.samples.pop_front() {
            Some(v) => {
                g.had_audio = true;
                v
            }
            None => {
                if g.had_audio {
                    underran_now = true;
                    g.had_audio = false;
                }
                0.0
            }
        };
        for buf in bufs.iter_mut() {
            if buf.m_data.is_null() {
                continue;
            }
            let ch = buf.m_number_channels.max(1) as usize;
            let total_floats = (buf.m_data_byte_size as usize) / 4;
            let slice = unsafe { std::slice::from_raw_parts_mut(buf.m_data as *mut f32, total_floats) };
            let base = frame * ch;
            for c in 0..ch {
                if base + c < slice.len() {
                    slice[base + c] = s;
                }
            }
        }
    }
    if underran_now {
        g.underruns = g.underruns.saturating_add(1);
    }
    0
}

fn first_buffer_frames(buf: &crate::sys_ffi::AudioBuffer) -> usize {
    let ch = buf.m_number_channels.max(1) as usize;
    (buf.m_data_byte_size as usize) / (4 * ch)
}

fn zero_buffers(bufs: &mut [crate::sys_ffi::AudioBuffer]) {
    for buf in bufs {
        if !buf.m_data.is_null() && buf.m_data_byte_size > 0 {
            let len = (buf.m_data_byte_size as usize) / 4;
            let slice = unsafe { std::slice::from_raw_parts_mut(buf.m_data as *mut f32, len) };
            slice.fill(0.0);
        }
    }
}

pub fn find_virtual_output_device() -> Option<(u32, String, String)> {
    let devs = list_virtual_or_output_devices();
    for needle in ["blackhole", "loopback", "vb-cable", "soundflower", "virtual"] {
        if let Some(hit) = devs
            .iter()
            .find(|(_, uid, name)| {
                name.to_ascii_lowercase().contains(needle)
                    || uid.to_ascii_lowercase().contains(needle)
            })
        {
            return Some(hit.clone());
        }
    }
    None
}

fn resolve_target_device(target: Option<&str>) -> Result<(u32, String), String> {
    let devs = list_virtual_or_output_devices();
    let trimmed = target.unwrap_or("").trim();
    if trimmed.eq_ignore_ascii_case("default") {
        if let Some((id, _, name)) = default_output_device() {
            return Ok((id, name));
        }
        if let Some((id, _, name)) = devs.first() {
            return Ok((*id, name.clone()));
        }
        return Err("No macOS audio output device available".to_string());
    }
    let treat_as_virtual = trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("auto")
        || trimmed.eq_ignore_ascii_case("CABLE Input");

    if treat_as_virtual {
        if let Some((id, _, name)) = find_virtual_output_device() {
            return Ok((id, name));
        }
        return Err(
            "No virtual audio device found on macOS. Install BlackHole 2ch (brew install blackhole-2ch) or set a macOS output device UID in settings.".to_string(),
        );
    }

    let low = trimmed.to_ascii_lowercase();
    if let Some((id, _, name)) = devs.iter().find(|(id, uid, name)| {
        uid == trimmed || id.to_string() == trimmed || name.eq_ignore_ascii_case(trimmed)
    }) {
        return Ok((*id, name.clone()));
    }
    if let Some((id, _, name)) = devs
        .iter()
        .find(|(_, _, name)| name.to_ascii_lowercase().contains(&low))
    {
        return Ok((*id, name.clone()));
    }
    Err(format!("macOS audio output device '{}' was not found", trimmed))
}

fn query_device_format(device_id: u32) -> (u32, bool) {
    let addr = AudioObjectPropertyAddress {
        selector: STREAM_FORMAT,
        scope: OUTPUT,
        element: 0,
    };
    let mut asbd = AudioStreamBasicDescription::default();
    let mut size = std::mem::size_of::<AudioStreamBasicDescription>() as u32;
    let status = unsafe {
        AudioObjectGetPropertyData(
            device_id,
            &addr,
            0,
            std::ptr::null(),
            &mut size,
            (&mut asbd as *mut AudioStreamBasicDescription).cast::<c_void>(),
        )
    };
    if status == 0 && asbd.m_sample_rate.is_finite() && asbd.m_sample_rate >= 8000.0 {
        let is_float_pcm = asbd.m_format_id == FORMAT_LPCM && (asbd.m_format_flags & FLAG_FLOAT) != 0;
        return (asbd.m_sample_rate.round() as u32, is_float_pcm);
    }
    let rate_addr = AudioObjectPropertyAddress {
        selector: NOMINAL_RATE,
        scope: OUTPUT,
        element: 0,
    };
    let mut rate = 0f64;
    let mut rsize = 8u32;
    if unsafe {
        AudioObjectGetPropertyData(
            device_id,
            &rate_addr,
            0,
            std::ptr::null(),
            &mut rsize,
            (&mut rate as *mut f64).cast::<c_void>(),
        )
    } == 0
        && rate.is_finite()
        && rate >= 8000.0
    {
        return (rate.round() as u32, true);
    }
    (48_000, true)
}

impl MacPcmPlayer {
    pub fn start(target_device: Option<&str>, max_buffer_ms: i32) -> Result<Arc<Self>, String> {
        let (device_id, device_name) = resolve_target_device(target_device)?;
        let (dst_rate, is_float) = query_device_format(device_id);
        if !is_float {
            tracing::warn!("macOS output device '{}' does not report float32 LPCM; audio may be silent", device_name);
        }
        let max_samples = ((dst_rate as usize) * (max_buffer_ms.clamp(50, 1000) as usize)) / 1000;
        let ring = Arc::new(Mutex::new(RingState {
            samples: VecDeque::with_capacity(max_samples.max(4096)),
            max_samples: max_samples.max(2048),
            dst_rate,
            underruns: 0,
            dropped_samples: 0,
            had_audio: false,
        }));
        let muted = Arc::new(AtomicBool::new(false));
        let cb_box = Box::new(CallbackBox {
            ring: Arc::clone(&ring),
            muted: Arc::clone(&muted),
        });
        let raw_cb_ptr = Box::into_raw(cb_box);
        let mut proc_id: AudioDeviceIOProcID = std::ptr::null_mut();
        let st = unsafe {
            AudioDeviceCreateIOProcID(device_id, io_proc, raw_cb_ptr.cast::<c_void>(), &mut proc_id)
        };
        if st != 0 || proc_id.is_null() {
            unsafe { drop(Box::from_raw(raw_cb_ptr)) };
            return Err(format!("AudioDeviceCreateIOProcID failed ({})", st));
        }
        let start_st = unsafe { AudioDeviceStart(device_id, proc_id) };
        if start_st != 0 {
            unsafe {
                AudioDeviceDestroyIOProcID(device_id, proc_id);
                drop(Box::from_raw(raw_cb_ptr));
            }
            return Err(format!("AudioDeviceStart failed ({})", start_st));
        }
        Ok(Arc::new(Self {
            device_id,
            device_name,
            io_proc_id: proc_id,
            ring,
            muted,
            raw_cb_ptr,
            stopped: AtomicBool::new(false),
        }))
    }

    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    pub fn set_muted(&self, m: bool) {
        self.muted.store(m, Ordering::Release);
    }

    pub fn push_pcm16(&self, pcm16: &[i16], src_rate: u32, gain: f32) -> f32 {
        if pcm16.is_empty() || src_rate == 0 {
            return 0.0;
        }
        let mut g = self.ring.lock().unwrap();
        let dst_rate = g.dst_rate;
        let out_len = if src_rate == dst_rate {
            pcm16.len()
        } else {
            ((pcm16.len() as u64 * dst_rate as u64) / src_rate as u64).max(1) as usize
        };

        let mut peak = 0.0f32;
        for i in 0..out_len {
            let sample_f = if src_rate == dst_rate {
                pcm16[i] as f32 / 32768.0
            } else {
                let pos = (i as f64) * (src_rate as f64) / (dst_rate as f64);
                let idx = pos.floor() as usize;
                let frac = (pos - idx as f64) as f32;
                let a = pcm16.get(idx).copied().unwrap_or(0) as f32 / 32768.0;
                let b = pcm16.get(idx + 1).copied().unwrap_or(pcm16[idx]) as f32 / 32768.0;
                a + (b - a) * frac
            };
            let scaled = (sample_f * gain).clamp(-1.0, 1.0);
            peak = peak.max(scaled.abs());
            if g.samples.len() >= g.max_samples {
                g.samples.pop_front();
                g.dropped_samples += 1;
            }
            g.samples.push_back(scaled);
        }
        peak
    }

    pub fn stats(&self) -> (i64, u64, i64) {
        let g = self.ring.lock().unwrap();
        let buffered_ms = ((g.samples.len() as i64) * 1000) / (g.dst_rate.max(1) as i64);
        let dropped_ms = ((g.dropped_samples as i64) * 1000) / (g.dst_rate.max(1) as i64);
        (buffered_ms, g.underruns, dropped_ms)
    }

    pub fn stop(&self) {
        if self.stopped.swap(true, Ordering::AcqRel) {
            return;
        }
        unsafe {
            let _ = AudioDeviceStop(self.device_id, self.io_proc_id);
            let _ = AudioDeviceDestroyIOProcID(self.device_id, self.io_proc_id);
        }
    }
}

impl Drop for MacPcmPlayer {
    fn drop(&mut self) {
        self.stop();
        if !self.raw_cb_ptr.is_null() {
            unsafe {
                drop(Box::from_raw(self.raw_cb_ptr));
            }
            self.raw_cb_ptr = std::ptr::null_mut();
        }
    }
}

/// Synthesize short speech text using built-in macOS `/usr/bin/say` into 24 kHz mono PCM16 bytes.
pub fn synthesize_macos_say_pcm24k(text: &str) -> Result<Vec<u8>, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("empty speech text".to_string());
    }
    let tmp = std::env::temp_dir().join(format!("hd_tts_{}.wav", uuid::Uuid::new_v4()));
    let out = Command::new("/usr/bin/say")
        .arg("-o")
        .arg(&tmp)
        .arg("--data-format=LEI16@24000")
        .arg("--channels=1")
        .arg(trimmed)
        .output()
        .map_err(|e| format!("say failed: {}", e))?;
    let bytes = std::fs::read(&tmp);
    let _ = std::fs::remove_file(&tmp);
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("say exited with error: {}", err.trim()));
    }
    let wav = bytes.map_err(|e| format!("read wav failed: {}", e))?;
    extract_wav_pcm_data(&wav).ok_or_else(|| "invalid WAV output from say".to_string())
}

pub fn extract_wav_pcm_data(wav: &[u8]) -> Option<Vec<u8>> {
    if wav.len() < 12 || &wav[0..4] != b"RIFF" || &wav[8..12] != b"WAVE" {
        return None;
    }
    let mut off = 12usize;
    while off + 8 <= wav.len() {
        let id = &wav[off..off + 4];
        let size = u32::from_le_bytes([wav[off + 4], wav[off + 5], wav[off + 6], wav[off + 7]]) as usize;
        off += 8;
        if id == b"data" {
            let end = off.saturating_add(size).min(wav.len());
            return Some(wav[off..end].to_vec());
        }
        off = off.saturating_add(size);
        if size % 2 == 1 {
            off = off.saturating_add(1);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_wav_data_chunk() {
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&40u32.to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&[0u8; 16]);
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&4u32.to_le_bytes());
        wav.extend_from_slice(&[1, 2, 3, 4]);
        assert_eq!(extract_wav_pcm_data(&wav), Some(vec![1, 2, 3, 4]));
    }
}
