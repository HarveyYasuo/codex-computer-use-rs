//! WASAPI loopback audio capture, gated by `SKY_ENABLE_AUDIO=1`.
//!
//! Produces a 24 kHz stereo 16-bit WAV file in the temp directory, matching the
//! observed `codex-computer-use-audio-<...>.wav` artefacts.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::core::{GUID, Interface};
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK, WAVEFORMATEX,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
};

const CLSID_MMDEVICE_ENUMERATOR: GUID = GUID::from_u128(0xbcde0395_e52f_467c_8e3d_c4579291692e);
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID =
    GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);
const KSDATAFORMAT_SUBTYPE_PCM: GUID =
    GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);
const TARGET_RATE: u32 = 24_000;
const MAX_SECONDS: u32 = 300;

pub fn enabled() -> bool {
    matches!(std::env::var("SKY_ENABLE_AUDIO").as_deref(), Ok("1"))
}

struct Format {
    channels: u16,
    rate: u32,
    bits: u16,
    block_align: u16,
    float: bool,
}

fn inspect(format: &WAVEFORMATEX) -> Result<Format, String> {
    if format.nChannels == 0 || format.nSamplesPerSec == 0 || format.wBitsPerSample == 0 {
        return Err("audio device reported an invalid mix format".to_string());
    }
    let mut float = format.wFormatTag == 3; // WAVE_FORMAT_IEEE_FLOAT
    if format.wFormatTag == 0xFFFE {
        // WAVE_FORMAT_EXTENSIBLE: the real format lives in the SubFormat GUID
        // at offset 24 of the packed structure.
        let sub_format = unsafe {
            std::ptr::read_unaligned(
                (format as *const WAVEFORMATEX as *const u8).add(24) as *const GUID,
            )
        };
        float = sub_format == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
        let pcm = sub_format == KSDATAFORMAT_SUBTYPE_PCM;
        if !float && !pcm {
            return Err("unsupported audio device sample format".to_string());
        }
    } else if format.wFormatTag != 1 && !float {
        let tag = format.wFormatTag;
        return Err(format!("unsupported audio device format tag {tag}"));
    }
    Ok(Format {
        channels: format.nChannels,
        rate: format.nSamplesPerSec,
        bits: format.wBitsPerSample,
        block_align: format.nBlockAlign,
        float,
    })
}

fn sample_i16(bytes: &[u8], format: &Format) -> f32 {
    match (format.float, format.bits) {
        (true, 32) if bytes.len() >= 4 => {
            let v = f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            if v.is_finite() { v.clamp(-1.0, 1.0) } else { 0.0 }
        }
        (false, 16) if bytes.len() >= 2 => {
            i16::from_le_bytes([bytes[0], bytes[1]]) as f32 / 32768.0
        }
        (false, 24) if bytes.len() >= 3 => {
            let raw = i32::from_le_bytes([0, bytes[0], bytes[1], bytes[2]]) >> 8;
            raw as f32 / 8_388_608.0
        }
        (false, 32) if bytes.len() >= 4 => {
            i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as f32 / 2_147_483_648.0
        }
        (false, 8) if !bytes.is_empty() => (bytes[0] as f32 - 128.0) / 128.0,
        _ => 0.0,
    }
}

pub struct Recorder {
    stop: Arc<AtomicBool>,
    done: Option<thread::JoinHandle<Result<PathBuf, String>>>,
}

impl Recorder {
    pub fn start(max_duration_ms: u32) -> Result<Self, String> {
        let requested_ms = max_duration_ms.clamp(500, MAX_SECONDS * 1000);
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let (tx, rx) = mpsc::channel::<Result<(), String>>();
        let handle = thread::spawn(move || capture(flag, requested_ms, tx));

        match rx.recv_timeout(Duration::from_secs(8)) {
            Ok(Ok(())) => Ok(Self { stop, done: Some(handle) }),
            Ok(Err(error)) => {
                let _ = handle.join();
                Err(error)
            }
            Err(_) => {
                stop.store(true, Ordering::SeqCst);
                let _ = handle.join();
                Err("timed out starting computer audio capture".to_string())
            }
        }
    }

    pub fn stop(mut self) -> Result<PathBuf, String> {
        self.stop.store(true, Ordering::SeqCst);
        match self.done.take() {
            Some(handle) => handle
                .join()
                .map_err(|_| "computer audio capture thread panicked".to_string())?,
            None => Err("computer audio recording was not started".to_string()),
        }
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.done.take() {
            let _ = handle.join();
        }
    }
}

fn capture(stop: Arc<AtomicBool>, requested_ms: u32, ready: mpsc::Sender<Result<(), String>>) -> Result<PathBuf, String> {
    unsafe {
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        if hr.is_err() {
            let error = format!("CoInitializeEx failed for audio capture: {hr:?}");
            let _ = ready.send(Err(error.clone()));
            return Err(error);
        }
    }
    let result = capture_inner(&stop, requested_ms, &ready);
    unsafe { CoUninitialize() };
    result
}

fn capture_inner(
    stop: &AtomicBool,
    requested_ms: u32,
    ready: &mpsc::Sender<Result<(), String>>,
) -> Result<PathBuf, String> {
    let open = || -> Result<(IAudioClient, IAudioCaptureClient, Format), String> {
        let enumerator: IMMDeviceEnumerator = unsafe {
            CoCreateInstance(
                &CLSID_MMDEVICE_ENUMERATOR,
                None::<&windows::core::IUnknown>,
                CLSCTX_ALL,
            )
            .map_err(|e| format!("audio device enumerator unavailable: {e}"))?
        };
        let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
            .map_err(|e| format!("no default audio output device: {e}"))?;
        let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
            .map_err(|e| format!("audio device activation failed: {e}"))?;
        let raw = unsafe { client.GetMixFormat() }
            .map_err(|e| format!("reading the audio mix format failed: {e}"))?;
        let format = unsafe { inspect(&*raw) };
        let format = match format {
            Ok(format) => format,
            Err(error) => {
                unsafe { CoTaskMemFree(Some(raw as *const core::ffi::c_void)) };
                return Err(error);
            }
        };
        let init = unsafe {
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK,
                0,
                0,
                raw,
                None,
            )
        };
        unsafe { CoTaskMemFree(Some(raw as *const core::ffi::c_void)) };
        init.map_err(|e| format!("initializing loopback audio capture failed: {e}"))?;
        let capture: IAudioCaptureClient = unsafe { client.GetService() }
            .map_err(|e| format!("obtaining the audio capture client failed: {e}"))?;
        Ok((client, capture, format))
    };

    let (client, capture, format) = open()?;
    unsafe { client.Start() }.map_err(|e| format!("starting audio capture failed: {e}"))?;
    let _ = ready.send(Ok(()));

    let mut pcm: Vec<i16> = Vec::new();
    let started = Instant::now();
    let max_duration = Duration::from_millis(requested_ms as u64);

    while !stop.load(Ordering::SeqCst) && started.elapsed() < max_duration {
        let mut saw_packet = false;
        loop {
            let packet = unsafe { capture.GetNextPacketSize() }.unwrap_or(0);
            if packet == 0 {
                break;
            }
            saw_packet = true;
            let mut data: *mut u8 = std::ptr::null_mut();
            let mut frames: u32 = 0;
            let mut flags: u32 = 0;
            let ok = unsafe { capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None) };
            if ok.is_err() {
                break;
            }
            if frames > 0 && !data.is_null() && (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) == 0 {
                let block = format.block_align as usize;
                let bytes = unsafe { std::slice::from_raw_parts(data, block * frames as usize) };
                for frame in 0..frames as usize {
                    let base = frame * block;
                    let left = sample_i16(&bytes[base..], &format);
                    let right = if format.channels >= 2 {
                        sample_i16(&bytes[base + (format.bits as usize / 8)..], &format)
                    } else {
                        left
                    };
                    pcm.push((left * 32767.0).clamp(-32768.0, 32767.0) as i16);
                    pcm.push((right * 32767.0).clamp(-32768.0, 32767.0) as i16);
                }
            }
            let _ = unsafe { capture.ReleaseBuffer(frames) };
        }
        if !saw_packet {
            thread::sleep(Duration::from_millis(12));
        }
    }
    let _ = unsafe { client.Stop() };

    let resampled = resample_to_24k_stereo(&pcm, format.rate);
    let path = temp_path();
    write_wav(&path, &resampled)?;
    Ok(path)
}

fn resample_to_24k_stereo(input: &[i16], source_rate: u32) -> Vec<i16> {
    if input.is_empty() || source_rate == 0 {
        return Vec::new();
    }
    if source_rate == TARGET_RATE {
        return input.to_vec();
    }
    let frames = input.len() / 2;
    let ratio = source_rate as f64 / TARGET_RATE as f64;
    let out_frames = ((frames as f64) / ratio).floor() as usize;
    let mut out = Vec::with_capacity(out_frames * 2);
    for n in 0..out_frames {
        let pos = n as f64 * ratio;
        let i0 = pos.floor() as usize;
        let i1 = (i0 + 1).min(frames.saturating_sub(1));
        let frac = pos - i0 as f64;
        for channel in 0..2 {
            let a = input[i0 * 2 + channel] as f64;
            let b = input[i1 * 2 + channel] as f64;
            out.push((a + (b - a) * frac).round() as i16);
        }
    }
    out
}

fn temp_path() -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or_default();
    std::env::temp_dir().join(format!(
        "codex-computer-use-audio-{}-{stamp}.wav",
        std::process::id()
    ))
}

fn write_wav(path: &PathBuf, samples: &[i16]) -> Result<(), String> {
    let mut file = BufWriter::new(
        File::create(path).map_err(|e| format!("creating {} failed: {e}", path.display()))?,
    );
    let channels: u16 = 2;
    let bits: u16 = 16;
    let data_len = (samples.len() * 2) as u32;
    let byte_rate = TARGET_RATE * channels as u32 * (bits as u32 / 8);
    let block_align = channels * (bits / 8);
    let mut header = Vec::with_capacity(44);
    header.extend_from_slice(b"RIFF");
    header.extend_from_slice(&(36 + data_len).to_le_bytes());
    header.extend_from_slice(b"WAVE");
    header.extend_from_slice(b"fmt ");
    header.extend_from_slice(&16u32.to_le_bytes());
    header.extend_from_slice(&1u16.to_le_bytes()); // PCM
    header.extend_from_slice(&channels.to_le_bytes());
    header.extend_from_slice(&TARGET_RATE.to_le_bytes());
    header.extend_from_slice(&byte_rate.to_le_bytes());
    header.extend_from_slice(&block_align.to_le_bytes());
    header.extend_from_slice(&bits.to_le_bytes());
    header.extend_from_slice(b"data");
    header.extend_from_slice(&data_len.to_le_bytes());
    file.write_all(&header).map_err(|e| format!("writing WAV header failed: {e}"))?;
    let mut bytes = Vec::with_capacity(samples.len() * 2);
    for sample in samples {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    file.write_all(&bytes).map_err(|e| format!("writing WAV samples failed: {e}"))?;
    file.flush().map_err(|e| format!("flushing WAV file failed: {e}"))?;
    Ok(())
}

/// Keep the trait import used on platforms where `Interface` is only needed
/// for method resolution.
#[allow(dead_code)]
fn _assert_interface<T: Interface>() {}
