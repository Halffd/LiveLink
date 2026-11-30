//! Native audio capture with `cpal`.
//!
//! The audio producers in [`crate::services::whisper_native::capture`] used
//! to shell out to `parecord` and parse the resulting WAV. That put a
//! desktop-only binary on the critical path and made microphone, monitor, and
//! application input different code paths for no reason the transcription
//! engine cared about.
//!
//! This module owns the shared piece: select one cpal input device, collect
//! interleaved PCM bytes, normalize them to f32 samples, and hand them to the
//! same resampler the file producer uses. It still leaves channel mixing and
//! resampling to [`crate::services::whisper_native::capture::resample_mono`],
//! because that rule already exists.

use std::sync::mpsc::{sync_channel, RecvTimeoutError};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use tracing::warn;

use crate::services::whisper_native::capture::CaptureError;

/// Default local microphone/monitor/app capture duration. Matches the old
/// network pull timeout, so behavior does not silently become shorter.
const DEFAULT_CAPTURE_SECONDS: u64 = 600;

/// Seconds of one live input capture, from
/// `LIVELINK_AUDIO_CAPTURE_SECONDS`. A live input has no defined end, so the
/// window must stay finite; the old command path enforced the same bound.
pub fn local_capture_seconds() -> u64 {
    std::env::var("LIVELINK_AUDIO_CAPTURE_SECONDS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|seconds| *seconds > 0)
        .unwrap_or(DEFAULT_CAPTURE_SECONDS)
}

/// Capture one named or default cpal input device for `seconds`.
///
/// Returns raw interleaved f32 samples, preserving channel layout; callers
/// mix and resample afterward. This does not know whether the device is a
/// microphone, desktop monitor, or application node, and the transcription
/// engine never learns that either.
pub fn capture_input(device: &str, seconds: u64) -> Result<Vec<f32>, CaptureError> {
    if seconds == 0 {
        return Err(CaptureError::Failed(
            "audio capture seconds must be greater than zero".to_string(),
        ));
    }

    let host = cpal::default_host();
    let requested = device.to_string();
    let device = find_input_device(&host, device)
        .ok_or_else(|| CaptureError::Failed(format!("no cpal input device named '{device}'")))?;
    let supported = device
        .default_input_config()
        .map_err(|error| CaptureError::Failed(format!("cpal input config: {error}")))?;
    let stream_config = supported.config();
    let (samples_tx, samples_rx) = sync_channel::<Vec<f32>>(8);

    let stream = device
        .build_input_stream_raw(
            &stream_config,
            supported.sample_format(),
            move |data, _| {
                let _ =
                    samples_tx.try_send(decode_sample_bytes(data.bytes(), data.sample_format()));
            },
            |error| warn!(error = %error, "cpal input stream error"),
            None,
        )
        .map_err(|error| CaptureError::Failed(format!("cpal input stream: {error}")))?;
    stream
        .play()
        .map_err(|error| CaptureError::Failed(format!("cpal play: {error}")))?;

    let deadline = Instant::now() + Duration::from_secs(seconds);
    let mut samples = Vec::new();
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        match samples_rx.recv_timeout(deadline - now) {
            Ok(chunk) => samples.extend(chunk),
            Err(RecvTimeoutError::Timeout) => break,
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    drop(stream);

    if samples.is_empty() {
        return Err(CaptureError::Failed(format!(
            "cpal produced no samples for input device '{requested}'; the device may be muted or unsupported"
        )));
    }
    Ok(samples)
}

/// Find a cpal input device. `default` selects the host's default input;
/// otherwise substring matching keeps selection usable without remembering
/// an exact backend-specific device label.

/// Stream rate/channel count for a named or default input device.
pub fn stream_info(device: &str) -> Result<(u32, u16), CaptureError> {
    let host = cpal::default_host();
    let device = find_input_device(&host, device)
        .ok_or_else(|| CaptureError::Failed(format!("no cpal input device named '{device}'")))?;
    let supported = device
        .default_input_config()
        .map_err(|error| CaptureError::Failed(format!("cpal input config: {error}")))?;
    Ok((supported.sample_rate().0, supported.channels()))
}

/// Find a cpal input device. `default` selects the host's default input;
/// otherwise substring matching keeps selection usable without remembering
/// an exact backend-specific device label.
fn find_input_device(host: &cpal::Host, requested: &str) -> Option<cpal::Device> {
    if requested.trim().is_empty() || requested.trim().eq_ignore_ascii_case("default") {
        return host.default_input_device();
    }

    let wanted = requested.trim().to_lowercase();
    host.input_devices().ok()?.find(|device| {
        device
            .name()
            .map(|name| {
                let name = name.to_lowercase();
                name == wanted || name.contains(&wanted)
            })
            .unwrap_or(false)
    })
}

/// Decode interleaved cpal bytes into f32 samples. Channels stay interleaved;
/// `capture::resample_mono` mixes them afterward.
pub fn decode_sample_bytes(bytes: &[u8], format: cpal::SampleFormat) -> Vec<f32> {
    match format {
        cpal::SampleFormat::F32 => bytes
            .chunks_exact(4)
            .map(|chunk| f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
            .collect(),
        cpal::SampleFormat::F64 => bytes
            .chunks_exact(8)
            .map(|chunk| {
                f64::from_le_bytes([
                    chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
                ]) as f32
            })
            .collect(),
        cpal::SampleFormat::I8 => bytes
            .iter()
            .map(|value| *value as i8 as f32 / 128.0)
            .collect(),
        cpal::SampleFormat::U8 => bytes
            .iter()
            .map(|value| (f32::from(*value) - 128.0) / 128.0)
            .collect(),
        cpal::SampleFormat::I16 => bytes
            .chunks_exact(2)
            .map(|chunk| i16::from_le_bytes([chunk[0], chunk[1]]) as f32 / 32_768.0)
            .collect(),
        cpal::SampleFormat::U16 => bytes
            .chunks_exact(2)
            .map(|chunk| (f32::from(u16::from_le_bytes([chunk[0], chunk[1]])) - 32768.0) / 32768.0)
            .collect(),
        cpal::SampleFormat::I32 => bytes
            .chunks_exact(4)
            .map(|chunk| {
                i32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) as f32
                    / 2_147_483_648.0
            })
            .collect(),
        cpal::SampleFormat::U32 => bytes
            .chunks_exact(4)
            .map(|chunk| {
                let value = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                ((value as f64 - 2_147_483_648.0) / 2_147_483_648.0) as f32
            })
            .collect(),
        cpal::SampleFormat::I64 => bytes
            .chunks_exact(8)
            .map(|chunk| {
                let value = i64::from_le_bytes([
                    chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
                ]);
                value as f32 / 9_223_372_036_854_775_808.0
            })
            .collect(),
        cpal::SampleFormat::U64 => bytes
            .chunks_exact(8)
            .map(|chunk| {
                let value = u64::from_le_bytes([
                    chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
                ]);
                ((value as f64 - 9_223_372_036_854_775_808.0) / 9_223_372_036_854_775_808.0) as f32
            })
            .collect(),
        // cpal keeps room for new formats; unsupported ones must not be
        // guessed at, because a wrong scale is worse than a reported failure.
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_capture_window_defaults_to_the_timeout_bound() {
        assert_eq!(local_capture_seconds(), DEFAULT_CAPTURE_SECONDS);
    }

    #[test]
    fn cpal_sample_formats_decode_to_normalized_f32() {
        let f32_samples = decode_sample_bytes(&0.5f32.to_le_bytes(), cpal::SampleFormat::F32);
        assert_eq!(f32_samples, vec![0.5]);

        let i16_samples = decode_sample_bytes(&i16::MAX.to_le_bytes(), cpal::SampleFormat::I16);
        assert!(i16_samples.iter().all(|sample| (sample - 1.0).abs() < 1e-3));

        let u16_samples = decode_sample_bytes(&32768u16.to_le_bytes(), cpal::SampleFormat::U16);
        assert!(u16_samples.iter().all(|sample| sample.abs() < 1e-3));

        let i8_samples = decode_sample_bytes(&[i8::MIN as u8], cpal::SampleFormat::I8);
        assert_eq!(i8_samples, vec![-1.0]);
    }

    #[test]
    fn zero_second_capture_is_rejected_rather_than_returning_silence() {
        let error = capture_input("default", 0).expect_err("zero second capture");
        assert!(
            matches!(error, CaptureError::Failed(ref message) if message.contains("greater than zero")),
            "unexpected error: {error:?}"
        );
    }
}
