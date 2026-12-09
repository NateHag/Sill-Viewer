//! Windows system audio capture via WASAPI Loopback (zero external drivers).
//!
//! Captures the default render endpoint as 48 kHz, 16-bit stereo PCM (Windows' own
//! AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM resamples any DAC sample rate/channel layout).
//! Drops pure digital silence so idle desktops use zero audio bandwidth.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
};

pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u16 = 2;
pub const AUDIO_BITS: u16 = 16;
const WAVE_FORMAT_PCM: u16 = 1;

pub struct AudioCapture {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl AudioCapture {
    pub fn start(on_packet: Arc<dyn Fn(Vec<u8>) + Send + Sync>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_t = stop.clone();
        let thread = std::thread::Builder::new()
            .name("wasapi-audio".into())
            .spawn(move || {
                let co_init = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
                while !stop_t.load(Ordering::Relaxed) {
                    if let Err(e) = capture_loop(&stop_t, &on_packet) {
                        if !stop_t.load(Ordering::Relaxed) {
                            log::warn!("WASAPI loopback audio stopped ({e}); retrying in 2 s");
                            for _ in 0..20 {
                                if stop_t.load(Ordering::Relaxed) {
                                    break;
                                }
                                std::thread::sleep(Duration::from_millis(100));
                            }
                        }
                    }
                }
                if co_init {
                    unsafe {
                        CoUninitialize();
                    }
                }
            })
            .ok();
        Self { stop, thread }
    }

    pub fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn capture_loop(
    stop: &AtomicBool,
    on_packet: &Arc<dyn Fn(Vec<u8>) + Send + Sync>,
) -> Result<(), String> {
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|e| format!("MMDeviceEnumerator: {e}"))?;
        let device = enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .map_err(|e| format!("GetDefaultAudioEndpoint: {e}"))?;
        let client: IAudioClient = device
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| format!("Activate IAudioClient: {e}"))?;

        let block_align = AUDIO_CHANNELS * (AUDIO_BITS / 8);
        let fmt = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM,
            nChannels: AUDIO_CHANNELS,
            nSamplesPerSec: AUDIO_SAMPLE_RATE,
            nAvgBytesPerSec: AUDIO_SAMPLE_RATE * block_align as u32,
            nBlockAlign: block_align,
            wBitsPerSample: AUDIO_BITS,
            cbSize: 0,
        };

        // 40 ms buffer duration (in 100-ns units)
        let buffer_duration = 400_000i64;
        let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        client
            .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, buffer_duration, 0, &fmt, None)
            .map_err(|e| format!("IAudioClient::Initialize: {e}"))?;

        let capture: IAudioCaptureClient = client
            .GetService()
            .map_err(|e| format!("GetService IAudioCaptureClient: {e}"))?;

        client.Start().map_err(|e| format!("IAudioClient::Start: {e}"))?;
        log::info!(
            "WASAPI loopback audio started ({AUDIO_SAMPLE_RATE} Hz, {AUDIO_CHANNELS} ch, {AUDIO_BITS}-bit PCM)"
        );

        let frame_bytes = block_align as usize;
        // Pack into ~20 ms chunks (960 stereo frames = 3,840 bytes)
        let target_pcm_bytes = (AUDIO_SAMPLE_RATE as usize / 50) * frame_bytes;
        let mut accum = Vec::with_capacity(target_pcm_bytes * 2);

        while !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(10));
            loop {
                let packet_len = match capture.GetNextPacketSize() {
                    Ok(n) => n,
                    Err(e) if e.code() == AUDCLNT_E_DEVICE_INVALIDATED => {
                        let _ = client.Stop();
                        return Err("audio output device changed".into());
                    }
                    Err(e) => {
                        let _ = client.Stop();
                        return Err(format!("GetNextPacketSize: {e}"));
                    }
                };
                if packet_len == 0 {
                    break;
                }
                let mut data_ptr: *mut u8 = std::ptr::null_mut();
                let mut num_frames = 0u32;
                let mut buf_flags = 0u32;
                if let Err(e) = capture.GetBuffer(
                    &mut data_ptr,
                    &mut num_frames,
                    &mut buf_flags,
                    None,
                    None,
                ) {
                    let _ = client.Stop();
                    return Err(format!("GetBuffer: {e}"));
                }
                let byte_len = num_frames as usize * frame_bytes;
                const AUDCLNT_BUFFERFLAGS_SILENT: u32 = 0x2;
                if (buf_flags & AUDCLNT_BUFFERFLAGS_SILENT) == 0 && !data_ptr.is_null() && byte_len > 0 {
                    let slice = std::slice::from_raw_parts(data_ptr, byte_len);
                    // Skip all-zero silence
                    if slice.iter().any(|&b| b != 0) {
                        accum.extend_from_slice(slice);
                    }
                }
                let _ = capture.ReleaseBuffer(num_frames);

                while accum.len() >= target_pcm_bytes {
                    let chunk: Vec<u8> = accum.drain(..target_pcm_bytes).collect();
                    let mut payload = Vec::with_capacity(6 + chunk.len());
                    payload.extend_from_slice(&AUDIO_SAMPLE_RATE.to_be_bytes());
                    payload.push(AUDIO_CHANNELS as u8);
                    payload.push(AUDIO_BITS as u8);
                    payload.extend_from_slice(&chunk);
                    on_packet(payload);
                }
            }
        }

        let _ = client.Stop();
        log::info!("WASAPI loopback audio stopped");
        Ok(())
    }
}
