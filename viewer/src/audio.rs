//! Cross-platform low-latency PCM audio playback (WASAPI on Windows, CoreAudio on macOS, ALSA on Linux).

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, Stream};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// Stereo interleaved float sample ring buffer capped at ~160 ms to prevent drift.
struct Ring {
    samples: VecDeque<f32>,
    max_samples: usize,
    src_rate: u32,
    dst_rate: u32,
    phase: f64,
    last_l: f32,
    last_r: f32,
}

impl Ring {
    fn new(dst_rate: u32) -> Self {
        Self {
            samples: VecDeque::with_capacity((dst_rate as usize) * 2 / 4),
            max_samples: (dst_rate as usize) * 2 * 160 / 1000,
            src_rate: 48_000,
            dst_rate: dst_rate.max(8_000),
            phase: 0.0,
            last_l: 0.0,
            last_r: 0.0,
        }
    }

    fn push_i16_stereo(&mut self, src_rate: u32, channels: u8, pcm: &[u8]) {
        if src_rate == 0 || channels == 0 {
            return;
        }
        self.src_rate = src_rate;
        let ch = channels as usize;
        let frame_bytes = ch * 2;
        let frames = pcm.len() / frame_bytes;
        if frames == 0 {
            return;
        }

        // Convert incoming PCM to stereo f32 frames at dst_rate (exact copy when rates match,
        // lightweight linear resample when local DAC uses a different rate such as 44.1 kHz).
        if src_rate == self.dst_rate {
            for f in 0..frames {
                let off = f * frame_bytes;
                let l = i16::from_le_bytes([pcm[off], pcm[off + 1]]) as f32 / 32768.0;
                let r = if ch >= 2 {
                    i16::from_le_bytes([pcm[off + 2], pcm[off + 3]]) as f32 / 32768.0
                } else {
                    l
                };
                self.samples.push_back(l);
                self.samples.push_back(r);
            }
        } else {
            let step = src_rate as f64 / self.dst_rate as f64;
            let (last_l, last_r) = (self.last_l, self.last_r);
            let sample_at = |idx: usize| -> (f32, f32) {
                if idx == 0 {
                    return (last_l, last_r);
                }
                let f = (idx - 1).min(frames - 1);
                let off = f * frame_bytes;
                let l = i16::from_le_bytes([pcm[off], pcm[off + 1]]) as f32 / 32768.0;
                let r = if ch >= 2 {
                    i16::from_le_bytes([pcm[off + 2], pcm[off + 3]]) as f32 / 32768.0
                } else {
                    l
                };
                (l, r)
            };
            let limit = frames as f64;
            while self.phase < limit {
                let i0 = self.phase.floor() as usize;
                let frac = (self.phase - i0 as f64) as f32;
                let (l0, r0) = sample_at(i0);
                let (l1, r1) = sample_at(i0 + 1);
                self.samples.push_back(l0 + (l1 - l0) * frac);
                self.samples.push_back(r0 + (r1 - r0) * frac);
                self.phase += step;
            }
            self.phase -= limit;
            let last_off = (frames - 1) * frame_bytes;
            self.last_l = i16::from_le_bytes([pcm[last_off], pcm[last_off + 1]]) as f32 / 32768.0;
            self.last_r = if ch >= 2 {
                i16::from_le_bytes([pcm[last_off + 2], pcm[last_off + 3]]) as f32 / 32768.0
            } else {
                self.last_l
            };
        }

        // Trim oldest samples if the buffer grew beyond ~160 ms so audio stays tightly synced.
        if self.samples.len() > self.max_samples {
            let drop_n = (self.samples.len() - self.max_samples / 2) & !1;
            self.samples.drain(..drop_n);
        }
    }

    fn pop_stereo(&mut self) -> (f32, f32) {
        if self.samples.len() >= 2 {
            let l = self.samples.pop_front().unwrap_or(0.0);
            let r = self.samples.pop_front().unwrap_or(0.0);
            (l, r)
        } else {
            (0.0, 0.0)
        }
    }

    fn clear(&mut self) {
        self.samples.clear();
        self.phase = 0.0;
    }
}

pub struct Player {
    ring: Arc<Mutex<Ring>>,
    enabled: Arc<AtomicBool>,
    _stream: Option<Stream>,
}

// Stream is kept alive inside Player and only dropped when the session ends.
unsafe impl Send for Player {}
unsafe impl Sync for Player {}

impl Player {
    pub fn open() -> Result<Self, String> {
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or_else(|| "no audio output device".to_string())?;
        let def_cfg = device
            .default_output_config()
            .map_err(|e| format!("default output config: {e}"))?;
        let out_rate = def_cfg.sample_rate().0;
        let out_ch = def_cfg.channels() as usize;
        let sample_format = def_cfg.sample_format();
        let config: cpal::StreamConfig = def_cfg.into();

        let ring = Arc::new(Mutex::new(Ring::new(out_rate)));
        let enabled = Arc::new(AtomicBool::new(false));
        let err_fn = |err| log::warn!("audio output stream error: {err}");

        let r_cb = ring.clone();
        let en_cb = enabled.clone();
        let stream = match sample_format {
            SampleFormat::F32 => device.build_output_stream(
                &config,
                move |data: &mut [f32], _| fill_output(data, out_ch, &r_cb, &en_cb, |v| v),
                err_fn,
                None,
            ),
            SampleFormat::I16 => device.build_output_stream(
                &config,
                move |data: &mut [i16], _| {
                    fill_output(data, out_ch, &r_cb, &en_cb, |v| {
                        (v.clamp(-1.0, 1.0) * 32767.0) as i16
                    })
                },
                err_fn,
                None,
            ),
            SampleFormat::U16 => device.build_output_stream(
                &config,
                move |data: &mut [u16], _| {
                    fill_output(data, out_ch, &r_cb, &en_cb, |v| {
                        ((v.clamp(-1.0, 1.0) * 0.5 + 0.5) * 65535.0) as u16
                    })
                },
                err_fn,
                None,
            ),
            other => return Err(format!("unsupported audio output format {other:?}")),
        }
        .map_err(|e| format!("build_output_stream: {e}"))?;

        stream.play().map_err(|e| format!("audio stream play: {e}"))?;
        log::info!("audio output ready ({out_rate} Hz, {out_ch} ch, {sample_format:?})");

        Ok(Self {
            ring,
            enabled,
            _stream: Some(stream),
        })
    }

    pub fn set_enabled(&self, on: bool) {
        self.enabled.store(on, Ordering::Relaxed);
        if !on {
            if let Ok(mut r) = self.ring.lock() {
                r.clear();
            }
        }
    }

    /// Feed one `AUDIO_DATA` (kind 207) payload: sampleRate(u32 BE) + channels(u8) + bits(u8) + PCM i16 LE.
    pub fn push_packet(&self, payload: &[u8]) {
        if !self.enabled.load(Ordering::Relaxed) || payload.len() <= 6 {
            return;
        }
        let rate = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
        let channels = payload[4];
        let bits = payload[5];
        if bits != 16 {
            return;
        }
        if let Ok(mut r) = self.ring.lock() {
            r.push_i16_stereo(rate, channels, &payload[6..]);
        }
    }
}

fn fill_output<T: Copy>(
    data: &mut [T],
    out_ch: usize,
    ring: &Arc<Mutex<Ring>>,
    enabled: &Arc<AtomicBool>,
    convert: impl Fn(f32) -> T,
) {
    let zero = convert(0.0);
    if !enabled.load(Ordering::Relaxed) || out_ch == 0 {
        data.fill(zero);
        return;
    }
    let Ok(mut r) = ring.try_lock() else {
        data.fill(zero);
        return;
    };
    for frame in data.chunks_exact_mut(out_ch) {
        let (l, rr) = r.pop_stereo();
        if out_ch == 1 {
            frame[0] = convert((l + rr) * 0.5);
        } else {
            frame[0] = convert(l);
            frame[1] = convert(rr);
            for extra in &mut frame[2..] {
                *extra = zero;
            }
        }
    }
}
