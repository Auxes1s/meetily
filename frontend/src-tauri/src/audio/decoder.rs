// Audio file decoder for retranscription feature
// Uses Symphonia to decode MP4/AAC audio files, with ffmpeg fallback for
// formats Symphonia can't handle (MKV, WebM, WMA)

use anyhow::{anyhow, Result};
use log::{debug, error, info, warn};
use rayon::prelude::*;
use std::borrow::Cow;
use std::path::Path;
use std::process::{Command, Stdio};

use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{DecoderOptions, CODEC_TYPE_NULL};
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

use super::audio_processing::{audio_to_mono, resample_audio};
use super::ffmpeg::find_ffmpeg_path;

/// Extensions requiring ffmpeg pre-conversion (Symphonia lacks these demuxers/codecs)
const FFMPEG_ONLY_EXTENSIONS: &[&str] = &["mkv", "webm", "wma"];

/// Progress callback for long-running operations
/// Returns current progress (0-100) and a message
pub type ProgressCallback = Box<dyn Fn(u32, &str) + Send>;

/// Decoded audio data from a file
#[derive(Debug, Clone)]
pub struct DecodedAudio {
    /// Raw audio samples (interleaved if stereo)
    pub samples: Vec<f32>,
    /// Sample rate of the decoded audio
    pub sample_rate: u32,
    /// Number of channels (1 = mono, 2 = stereo)
    pub channels: u16,
    /// Duration in seconds
    pub duration_seconds: f64,
}

impl DecodedAudio {
    /// Convert decoded audio to Whisper-compatible 16kHz mono f32 format.
    pub fn to_whisper_format(&self) -> Vec<f32> {
        let mut converter = WhisperConverter::new(self.sample_rate, self.channels);
        converter.push(&self.samples);
        converter.finish()
    }
}

/// 16kHz mono audio, ready for VAD and transcription
pub struct WhisperAudio {
    pub samples: Vec<f32>,
    /// Duration of the source file in seconds
    pub duration_seconds: f64,
}

const WHISPER_SAMPLE_RATE: u32 = 16000;

/// Converts decoded audio to 16kHz mono as it arrives.
///
/// Performs mono conversion, resampling, and normalization. Only audio waiting
/// to be resampled is held at the source rate, so memory follows the 16kHz mono
/// output rather than the source file.
struct WhisperConverter {
    sample_rate: u32,
    channels: u16,
    /// Mono samples at the source rate, waiting to be resampled
    pending: Vec<f32>,
    /// Loudest source sample, used to normalize the output
    peak: f32,
    output: Vec<f32>,
}

impl WhisperConverter {
    /// Audio up to this length (5 min at 48kHz) is resampled in one pass.
    /// Longer audio goes through the sinc resampler in chunks. Linear
    /// interpolation (fast_resample) was removed because it lacks an
    /// anti-aliasing filter, causing aliasing artifacts that make VAD miss
    /// ~99% of speech in long recordings.
    const LARGE_FILE_THRESHOLD: usize = 14_400_000;

    fn new(sample_rate: u32, channels: u16) -> Self {
        Self {
            sample_rate,
            channels,
            pending: Vec::new(),
            peak: 0.0,
            output: Vec::new(),
        }
    }

    /// Add interleaved samples
    fn push(&mut self, samples: &[f32]) {
        let mut mono = audio_to_mono(samples, self.channels);
        for sample in &mut mono {
            if !sample.is_finite() {
                *sample = 0.0;
            }
            self.peak = self.peak.max(sample.abs());
        }
        if self.sample_rate == WHISPER_SAMPLE_RATE {
            self.output.extend_from_slice(&mono);
            return;
        }
        self.pending.extend_from_slice(&mono);
        if self.pending.len() > Self::LARGE_FILE_THRESHOLD {
            let resampled = resample_chunks(&self.pending, self.sample_rate, false, &mut self.output);
            self.pending.drain(..resampled);
        }
    }

    fn finish(mut self) -> Vec<f32> {
        if self.output.is_empty() {
            self.output = resample_audio(&self.pending, self.sample_rate, WHISPER_SAMPLE_RATE);
        } else {
            resample_chunks(&self.pending, self.sample_rate, true, &mut self.output);
        }
        normalize_audio_samples(&mut self.output, self.peak);
        self.output
    }
}

/// Resample audio in 60-second chunks through the sinc resampler and append it
/// to `output`. Returns how many input samples were used.
///
/// Chunks are resampled in parallel via [`rayon`], then merged in order with a
/// 100ms cross-fade to eliminate discontinuities at chunk boundaries. Unless
/// `at_end` is set, a chunk that is still missing samples is left for the next
/// call, so the result does not depend on how the input was divided.
fn resample_chunks(input: &[f32], from_rate: u32, at_end: bool, output: &mut Vec<f32>) -> usize {
    let chunk_samples = from_rate as usize * 60;
    let overlap_input = from_rate as usize / 10;
    let chunk_with_overlap = chunk_samples + overlap_input;
    let ratio = WHISPER_SAMPLE_RATE as f64 / from_rate as f64;
    let overlap_output = (overlap_input as f64 * ratio) as usize;

    let mut chunks: Vec<&[f32]> = Vec::new();
    let mut start = 0;
    while start < input.len() && (at_end || input.len() - start >= chunk_with_overlap) {
        chunks.push(&input[start..(start + chunk_with_overlap).min(input.len())]);
        start += chunk_samples;
    }

    let resampled_chunks: Vec<Vec<f32>> = chunks
        .par_iter()
        .map(|chunk| resample_audio(chunk, from_rate, WHISPER_SAMPLE_RATE))
        .collect();

    for resampled in resampled_chunks {
        // Cross-fade the start of this chunk with the tail of the previous one
        let fade_len = overlap_output.min(resampled.len()).min(output.len());
        let fade_start = output.len() - fade_len;
        for i in 0..fade_len {
            let t = i as f32 / fade_len as f32;
            output[fade_start + i] = output[fade_start + i] * (1.0 - t) + resampled[i] * t;
        }
        output.extend_from_slice(&resampled[fade_len..]);
    }

    start.min(input.len())
}

/// Normalize audio samples to the valid range (-1.0 to 1.0)
///
/// Some audio files have samples outside this range, so everything is scaled by
/// their `peak`. The clamp catches the sinc resampler, which can overshoot
/// slightly (Gibbs phenomenon) and make VAD reject the samples.
fn normalize_audio_samples(samples: &mut [f32], peak: f32) {
    let scale = if peak > 1.0 {
        info!("Audio samples exceed valid range (max: {:.3}), normalizing...", peak);
        1.0 / peak
    } else {
        1.0
    };
    for sample in samples {
        *sample = (*sample * scale).clamp(-1.0, 1.0);
    }
}

/// Check if a file extension requires ffmpeg pre-conversion
fn needs_ffmpeg_conversion(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|ext| FFMPEG_ONLY_EXTENSIONS.contains(&ext.to_lowercase().as_str()))
        .unwrap_or(false)
}

/// Convert an audio file to WAV using ffmpeg for formats Symphonia can't decode.
///
/// Returns a `TempPath` that auto-deletes the temporary WAV file when dropped.
/// The caller must keep the `TempPath` alive until decoding of the WAV is complete.
fn convert_to_wav_with_ffmpeg(
    input_path: &Path,
    progress_callback: Option<&ProgressCallback>,
) -> Result<tempfile::TempPath> {
    let ffmpeg_path = find_ffmpeg_path().ok_or_else(|| {
        anyhow!(
            "FFmpeg not found. FFmpeg is required to decode .{} files. \
             It will be downloaded automatically on next launch, or install it manually.",
            input_path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("this format")
        )
    })?;

    // Create temp file in the same directory as the input to avoid cross-device issues
    let parent_dir = input_path.parent().unwrap_or_else(|| Path::new("."));
    let temp_file = tempfile::Builder::new()
        .prefix(".meetily_decode_")
        .suffix(".wav")
        .tempfile_in(parent_dir)
        .map_err(|e| anyhow!("Failed to create temporary WAV file: {}", e))?;

    let temp_path = temp_file.into_temp_path();

    info!(
        "Converting .{} to temporary WAV via ffmpeg: {} -> {}",
        input_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("unknown"),
        input_path.display(),
        temp_path.display()
    );

    if let Some(cb) = progress_callback {
        cb(0, "Converting audio format with FFmpeg...");
    }

    let input_str = input_path
        .to_str()
        .ok_or_else(|| anyhow!("Invalid input path (non-UTF8)"))?;
    let output_str = temp_path
        .to_str()
        .ok_or_else(|| anyhow!("Invalid temp path (non-UTF8)"))?;

    let mut command = Command::new(&ffmpeg_path);
    command
        .args([
            "-i", input_str,
            "-vn",                  // Strip video tracks
            "-acodec", "pcm_s16le", // Output PCM WAV (Symphonia handles natively)
            "-y",                   // Overwrite without prompt
            output_str,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    // Hide console window on Windows
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        command.creation_flags(CREATE_NO_WINDOW);
    }

    debug!("FFmpeg conversion command: {:?}", command);

    #[allow(clippy::zombie_processes)]
    let child = command
        .spawn()
        .map_err(|e| anyhow!("Failed to spawn ffmpeg process: {}", e))?;

    let output = child
        .wait_with_output()
        .map_err(|e| anyhow!("Failed to wait for ffmpeg process: {}", e))?;

    let stderr_text = String::from_utf8_lossy(&output.stderr);
    debug!("FFmpeg stderr: {}", stderr_text);

    if !output.status.success() {
        error!(
            "FFmpeg conversion failed (exit code: {}): {}",
            output.status, stderr_text
        );
        return Err(anyhow!(
            "FFmpeg conversion failed with exit code: {}. \
             The file may be corrupted or in an unsupported format.",
            output.status
        ));
    }

    // Verify output file exists and has content
    let output_meta = std::fs::metadata(&temp_path)
        .map_err(|e| anyhow!("FFmpeg output file not found: {}", e))?;

    if output_meta.len() == 0 {
        return Err(anyhow!(
            "FFmpeg produced an empty output file. The input may contain no audio."
        ));
    }

    if let Some(cb) = progress_callback {
        cb(100, "FFmpeg conversion complete");
    }

    info!(
        "FFmpeg conversion complete: {} bytes output",
        output_meta.len()
    );

    Ok(temp_path)
}

/// Decode an audio file (MP4, M4A, WAV, etc.) to raw samples.
///
/// This holds the whole file in memory at its original sample rate and channel
/// count. Use [`decode_to_whisper_format`] for recordings.
pub fn decode_audio_file(path: &Path) -> Result<DecodedAudio> {
    let mut samples = Vec::new();
    let track = decode_packets(path, None, |packet, _, _| samples.extend_from_slice(packet))?;
    Ok(DecodedAudio {
        samples,
        sample_rate: track.sample_rate,
        channels: track.channels,
        duration_seconds: track.duration_seconds,
    })
}

/// Decode an audio file (MP4, M4A, WAV, etc.) straight to 16kHz mono, without
/// holding the original audio in memory.
pub fn decode_to_whisper_format(
    path: &Path,
    progress_callback: Option<ProgressCallback>,
) -> Result<WhisperAudio> {
    let mut converter: Option<WhisperConverter> = None;
    let track = decode_packets(path, progress_callback, |packet, sample_rate, channels| {
        converter
            .get_or_insert_with(|| WhisperConverter::new(sample_rate, channels))
            .push(packet);
    })?;
    Ok(WhisperAudio {
        samples: converter.map(WhisperConverter::finish).unwrap_or_default(),
        duration_seconds: track.duration_seconds,
    })
}

/// Measure a file's duration by decoding it, for files without usable metadata
pub fn decode_duration_seconds(path: &Path) -> Result<f64> {
    decode_packets(path, None, |_, _, _| {}).map(|track| track.duration_seconds)
}

struct DecodedTrack {
    sample_rate: u32,
    channels: u16,
    duration_seconds: f64,
}

/// Decode an audio file, passing each packet's interleaved samples, sample rate,
/// and channel count to `on_packet`
fn decode_packets(
    path: &Path,
    progress_callback: Option<ProgressCallback>,
    mut on_packet: impl FnMut(&[f32], u32, u16),
) -> Result<DecodedTrack> {
    info!("Decoding audio file: {}", path.display());

    // FFmpeg pre-conversion for unsupported formats (MKV, WebM, WMA).
    // If the file is in a format Symphonia can't decode, use ffmpeg to convert
    // it to a temporary WAV file first, then decode the WAV with Symphonia.
    // The _temp_wav_guard keeps the temp file alive until decoding completes,
    // then auto-deletes it when dropped (even on error/panic).
    let (_temp_wav_guard, decode_path): (Option<tempfile::TempPath>, Cow<'_, Path>) =
        if needs_ffmpeg_conversion(path) {
            info!(
                "Format requires ffmpeg pre-conversion: .{}",
                path.extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("unknown")
            );
            let temp_path = convert_to_wav_with_ffmpeg(path, progress_callback.as_ref())?;
            let wav_path = temp_path.to_path_buf();
            (Some(temp_path), Cow::Owned(wav_path))
        } else {
            (None, Cow::Borrowed(path))
        };

    // Open the file (use decode_path which may be the temp WAV)
    let file = std::fs::File::open(decode_path.as_ref())
        .map_err(|e| anyhow!("Failed to open audio file '{}': {}", decode_path.display(), e))?;

    let mss = MediaSourceStream::new(Box::new(file), Default::default());

    // Set up format hint based on file extension
    let mut hint = Hint::new();
    if let Some(ext) = decode_path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }

    // Probe the file format
    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .map_err(|e| anyhow!("Failed to probe audio format: {}", e))?;

    let mut format = probed.format;

    // Find the first audio track
    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        .ok_or_else(|| anyhow!("No audio track found in file"))?;

    let track_id = track.id;

    // Get audio parameters
    let mut sample_rate = track
        .codec_params
        .sample_rate
        .ok_or_else(|| anyhow!("Unknown sample rate"))?;

    let mut channels = track
        .codec_params
        .channels
        .map(|c| c.count() as u16)
        .unwrap_or(1);

    debug!(
        "Audio track: {}Hz, {} channels (from metadata)",
        sample_rate, channels
    );

    // Create the decoder
    let mut decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .map_err(|e| anyhow!("Failed to create decoder: {}", e))?;

    // Decode all packets
    let mut total_samples = 0usize;
    let mut sample_buf: Option<SampleBuffer<f32>> = None;

    // Calculate expected duration for progress tracking
    let expected_duration = track.codec_params.n_frames
        .map(|frames| frames as f64 / sample_rate as f64);

    let mut last_progress = 0u32;

    loop {
        // Get the next packet
        let packet = match format.next_packet() {
            Ok(packet) => packet,
            Err(symphonia::core::errors::Error::IoError(ref e))
                if e.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                // End of file
                break;
            }
            Err(e) => {
                warn!("Error reading packet: {}", e);
                break;
            }
        };

        // Skip packets from other tracks
        if packet.track_id() != track_id {
            continue;
        }

        // Decode the packet
        match decoder.decode(&packet) {
            Ok(decoded) => {
                // Initialize sample buffer if needed
                if sample_buf.is_none() {
                    let spec = *decoded.spec();
                    let duration = decoded.capacity() as u64;
                    // Detect actual channel count from decoded audio (metadata may be wrong/missing)
                    let actual_channels = spec.channels.count() as u16;
                    if actual_channels != channels {
                        info!(
                            "Channel count corrected: metadata={} actual={} (using actual)",
                            channels, actual_channels
                        );
                        channels = actual_channels;
                    }
                    // Detect actual sample rate from decoded audio. The container can
                    // declare a different rate than the decoder produces: HE-AAC (SBR)
                    // files declare e.g. 48000 Hz, but Symphonia has no SBR support and
                    // decodes the AAC-LC core at half that rate. Trusting the container
                    // rate makes the audio play at 2x speed and halves the duration.
                    let actual_rate = spec.rate;
                    if actual_rate != sample_rate {
                        info!(
                            "Sample rate corrected: metadata={} actual={} (using actual)",
                            sample_rate, actual_rate
                        );
                        sample_rate = actual_rate;
                    }
                    sample_buf = Some(SampleBuffer::<f32>::new(duration, spec));
                }

                // Copy samples to buffer
                if let Some(ref mut buf) = sample_buf {
                    buf.copy_interleaved_ref(decoded);
                    total_samples += buf.samples().len();
                    on_packet(buf.samples(), sample_rate, channels);
                }

                // Emit progress updates (every 10%)
                if let (Some(callback), Some(expected)) = (&progress_callback, expected_duration) {
                    // Compare durations: the metadata may have the wrong rate or channel count
                    let duration = total_samples as f64 / channels as f64 / sample_rate as f64;
                    let current_progress = (duration / expected * 100.0) as u32;
                    if current_progress >= last_progress + 10 && current_progress <= 100 {
                        last_progress = current_progress;
                        callback(current_progress, &format!("Decoding audio: {}%", current_progress));
                    }
                }
            }
            Err(e) => {
                warn!("Error decoding packet: {}", e);
                continue;
            }
        }
    }

    // Ensure we report 100% completion
    if let Some(callback) = &progress_callback {
        callback(100, "Decoding complete");
    }

    if total_samples == 0 {
        return Err(anyhow!("No audio samples decoded from file"));
    }

    let total_frames = total_samples / channels as usize;
    let duration_seconds = total_frames as f64 / sample_rate as f64;

    info!(
        "Decoded {} samples ({:.2}s) at {}Hz, {} channels",
        total_samples,
        duration_seconds,
        sample_rate,
        channels
    );

    Ok(DecodedTrack {
        sample_rate,
        channels,
        duration_seconds,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    fn chunked_resample(input: &[f32], from_rate: u32) -> Vec<f32> {
        let mut output = Vec::new();
        resample_chunks(input, from_rate, true, &mut output);
        output
    }

    fn normalized(samples: Vec<f32>) -> Vec<f32> {
        DecodedAudio { samples, sample_rate: 16000, channels: 1, duration_seconds: 0.0 }.to_whisper_format()
    }

    #[test]
    fn test_decode_he_aac_uses_decoded_rate_not_container_rate() {
        // HE-AAC (SBR) fixture: the container declares 48 kHz stereo, but
        // Symphonia has no SBR support and decodes only the AAC-LC core at
        // 24 kHz. Trusting the container rate halves the duration and makes
        // the audio play at 2x speed, which truncated long imported
        // recordings to half their length.
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/he_aac_48k_5s.m4a");
        let decoded = decode_audio_file(&path).expect("failed to decode HE-AAC fixture");

        assert_eq!(
            decoded.sample_rate, 24000,
            "sample_rate must come from the decoder output, not container metadata"
        );
        assert!(
            (decoded.duration_seconds - 5.16).abs() < 0.5,
            "duration must be ~5s (was reported as ~2.6s before the fix), got {:.2}s",
            decoded.duration_seconds
        );

        // The 16 kHz conversion must preserve the real duration as well.
        let whisper_samples = decoded.to_whisper_format();
        let duration_16k = whisper_samples.len() as f64 / 16000.0;
        assert!(
            (duration_16k - 5.16).abs() < 0.5,
            "whisper-format duration must be ~5s, got {:.2}s",
            duration_16k
        );
    }

    #[test]
    fn test_to_whisper_format_mono_16k() {
        // Already in correct format
        let audio = DecodedAudio {
            samples: vec![0.1, 0.2, 0.3],
            sample_rate: 16000,
            channels: 1,
            duration_seconds: 0.0001875,
        };

        let result = audio.to_whisper_format();
        assert_eq!(result.len(), 3);
    }

    #[test]
    fn test_to_whisper_format_stereo_to_mono() {
        // Stereo input
        let audio = DecodedAudio {
            samples: vec![0.2, 0.4, 0.6, 0.8], // 2 stereo frames
            sample_rate: 16000,
            channels: 2,
            duration_seconds: 0.000125,
        };

        let result = audio.to_whisper_format();
        assert_eq!(result.len(), 2); // Should be mono now
        // Average of (0.2, 0.4) = 0.3 and (0.6, 0.8) = 0.7
        assert!((result[0] - 0.3).abs() < 0.001);
        assert!((result[1] - 0.7).abs() < 0.001);
    }

    #[test]
    fn test_to_whisper_format_resamples_48k_to_16k() {
        // 48kHz mono input - should be downsampled to 16kHz
        // Use a larger sample to ensure resampler works correctly
        // 48000 samples at 48kHz = 1 second → 16000 samples at 16kHz
        let audio = DecodedAudio {
            samples: vec![0.5; 4800], // 0.1 seconds at 48kHz
            sample_rate: 48000,
            channels: 1,
            duration_seconds: 4800.0 / 48000.0,
        };

        let result = audio.to_whisper_format();
        // Output length should be approximately input_len / 3 (16000/48000 ratio)
        // 4800 / 3 = 1600
        assert!(!result.is_empty(), "Result should not be empty");
        assert!(result.len() > 1000 && result.len() < 2000,
            "Expected ~1600 samples, got {}", result.len());
    }

    #[test]
    fn test_decode_progress_follows_the_audio() {
        // Symphonia only learns that this M4A track is stereo by decoding it
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/aac_stereo_48k_2s.m4a");
        let decoded = Arc::new(AtomicUsize::new(0));
        let updates = Arc::new(Mutex::new(Vec::new()));
        let (decoded_so_far, sink) = (decoded.clone(), updates.clone());
        let progress: ProgressCallback = Box::new(move |percent, _| {
            sink.lock().unwrap().push((percent, decoded_so_far.load(Ordering::Relaxed)));
        });

        decode_packets(&path, Some(progress), |packet, _, channels| {
            assert_eq!(channels, 2);
            decoded.fetch_add(packet.len(), Ordering::Relaxed);
        })
        .unwrap();

        let updates = updates.lock().unwrap();
        let total = decoded.load(Ordering::Relaxed) as f64;
        assert!(updates.len() >= 10, "only {} updates", updates.len());
        for &(percent, samples) in updates.iter() {
            let actual = samples as f64 / total * 100.0;
            assert!((percent as f64 - actual).abs() < 5.0, "reported {percent}% at {actual:.0}%");
        }
    }

    #[test]
    fn test_chunked_resample_does_not_depend_on_how_audio_arrives() {
        // Two full 60-second chunks and a short one. At 16kHz the resampler only
        // copies, so any lost, repeated, or shifted audio shows up in the output.
        let input: Vec<f32> = (0..130 * 16000).map(|i| (i as f32 * 0.3).sin() * 0.5).collect();
        let at_once = chunked_resample(&input, 16000);
        assert_eq!(at_once.len(), input.len());
        assert!(at_once.iter().zip(&input).all(|(out, sample)| (out - sample).abs() < 1e-6));

        // The second size completes a chunk but not yet its overlap with the next one.
        for packet_size in [200_001, 961_000] {
            let mut pending = Vec::new();
            let mut streamed = Vec::new();
            for packet in input.chunks(packet_size) {
                pending.extend_from_slice(packet);
                let used = resample_chunks(&pending, 16000, false, &mut streamed);
                pending.drain(..used);
            }
            assert!(pending.len() < 61 * 16000, "{} samples were held back", pending.len());
            resample_chunks(&pending, 16000, true, &mut streamed);
            assert!(streamed == at_once, "packets of {packet_size} changed the result");
        }
    }

    #[test]
    fn test_chunked_resample_same_rate() {
        let input = vec![0.1, 0.2, 0.3, 0.4, 0.5];
        let result = chunked_resample(&input, 16000);
        assert_eq!(result.len(), input.len());
        for (i, &sample) in result.iter().enumerate() {
            assert!((sample - input[i]).abs() < 0.001);
        }
    }

    #[test]
    fn test_chunked_resample_empty_input() {
        let input: Vec<f32> = vec![];
        let result = chunked_resample(&input, 48000);
        assert!(result.is_empty());
    }

    #[test]
    fn test_chunked_resample_downsamples_correctly() {
        // 48kHz to 16kHz = 3x downsampling with a 2-second signal
        let input: Vec<f32> = (0..96000).map(|i| (i as f32 / 96000.0)).collect();
        let result = chunked_resample(&input, 48000);

        // Output should be approximately 1/3 the length
        let expected_len = 96000.0 * (16000.0 / 48000.0);
        assert!(
            (result.len() as f64 - expected_len).abs() < 200.0,
            "Expected ~{} samples, got {}",
            expected_len,
            result.len()
        );
    }

    #[test]
    fn test_chunked_resample_preserves_signal_range() {
        // 1 second of sine wave at 44100Hz
        let input: Vec<f32> = (0..44100)
            .map(|i| (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 44100.0).sin())
            .collect();
        let result = chunked_resample(&input, 44100);

        for sample in &result {
            assert!(
                *sample >= -1.1 && *sample <= 1.1,
                "Sample {} out of expected range",
                sample
            );
        }
    }

    #[test]
    fn test_chunked_resample_matches_single_pass() {
        // Verify chunked output is close to single-pass for small files
        let input: Vec<f32> = (0..48000)
            .map(|i| (2.0 * std::f32::consts::PI * 300.0 * i as f32 / 48000.0).sin() * 0.5)
            .collect();

        let single_pass = resample_audio(&input, 48000, 16000);
        let chunked = chunked_resample(&input, 48000);

        // Lengths should be very close
        let len_diff = (single_pass.len() as i64 - chunked.len() as i64).unsigned_abs();
        assert!(
            len_diff < 50,
            "Length mismatch: single_pass={}, chunked={}",
            single_pass.len(),
            chunked.len()
        );

        // Compare overlapping samples (allow some tolerance at chunk boundaries)
        let compare_len = single_pass.len().min(chunked.len());
        let mut max_diff = 0.0f32;
        for i in 0..compare_len {
            let diff = (single_pass[i] - chunked[i]).abs();
            max_diff = max_diff.max(diff);
        }
        // Chunk boundaries may introduce small discontinuities
        assert!(
            max_diff < 0.15,
            "Max sample difference too large: {}",
            max_diff
        );
    }

    #[test]
    fn test_decoded_audio_duration_calculation() {
        let audio = DecodedAudio {
            samples: vec![0.0; 48000], // 1 second at 48kHz mono
            sample_rate: 48000,
            channels: 1,
            duration_seconds: 1.0,
        };

        // Duration should be samples / sample_rate for mono
        let calculated_duration = audio.samples.len() as f64 / audio.sample_rate as f64;
        assert!((calculated_duration - audio.duration_seconds).abs() < 0.001);
    }

    #[test]
    fn test_decoded_audio_stereo_duration() {
        let audio = DecodedAudio {
            samples: vec![0.0; 96000], // 1 second at 48kHz stereo (2 channels)
            sample_rate: 48000,
            channels: 2,
            duration_seconds: 1.0,
        };

        // Duration should be samples / (sample_rate * channels) for stereo
        let frames = audio.samples.len() / audio.channels as usize;
        let calculated_duration = frames as f64 / audio.sample_rate as f64;
        assert!((calculated_duration - audio.duration_seconds).abs() < 0.001);
    }

    #[test]
    fn test_to_whisper_format_handles_large_file_threshold() {
        // Test that large files use chunked sinc resampling path
        // LARGE_FILE_THRESHOLD is 14_400_000 samples
        // We'll test with a smaller sample to verify the path selection logic works
        let audio = DecodedAudio {
            samples: vec![0.5; 1000], // Small file
            sample_rate: 48000,
            channels: 1,
            duration_seconds: 1000.0 / 48000.0,
        };

        let result = audio.to_whisper_format();
        // Should complete without error and produce valid output
        assert!(!result.is_empty());
        assert!(result.len() < 1000); // Downsampled
    }

    #[test]
    fn test_normalize_audio_samples_already_normalized() {
        let samples = vec![0.5, -0.5, 0.0, 0.9, -0.9];
        let result = normalized(samples.clone());
        // Should be unchanged (already in range)
        for (i, &s) in result.iter().enumerate() {
            assert!((s - samples[i]).abs() < 0.001);
        }
    }

    #[test]
    fn test_normalize_audio_samples_exceeds_range() {
        let samples = vec![0.5, -0.5, 2.0, -1.5]; // max_abs = 2.0
        let result = normalized(samples);
        // All samples should be scaled by 0.5 (1.0 / 2.0)
        assert!((result[0] - 0.25).abs() < 0.001);
        assert!((result[1] - -0.25).abs() < 0.001);
        assert!((result[2] - 1.0).abs() < 0.001);
        assert!((result[3] - -0.75).abs() < 0.001);
    }

    #[test]
    fn test_normalize_audio_samples_handles_nan() {
        let samples = vec![0.5, f32::NAN, 0.3];
        let result = normalized(samples);
        assert!((result[0] - 0.5).abs() < 0.001);
        assert_eq!(result[1], 0.0); // NaN replaced with 0
        assert!((result[2] - 0.3).abs() < 0.001);
    }

    #[test]
    fn test_normalize_audio_samples_handles_infinity() {
        let samples = vec![0.5, f32::INFINITY, -0.3];
        let result = normalized(samples);
        assert!((result[0] - 0.5).abs() < 0.001); // preserved
        assert_eq!(result[1], 0.0); // infinity → 0
        assert!((result[2] - (-0.3)).abs() < 0.001); // preserved
    }

    #[test]
    fn test_needs_ffmpeg_conversion() {
        assert!(needs_ffmpeg_conversion(Path::new("video.mkv")));
        assert!(needs_ffmpeg_conversion(Path::new("audio.webm")));
        assert!(needs_ffmpeg_conversion(Path::new("audio.wma")));
        // Case insensitive
        assert!(needs_ffmpeg_conversion(Path::new("meeting.MKV")));
        assert!(needs_ffmpeg_conversion(Path::new("audio.WMA")));
        assert!(needs_ffmpeg_conversion(Path::new("audio.WebM")));
        // Symphonia-native formats should NOT need ffmpeg
        assert!(!needs_ffmpeg_conversion(Path::new("audio.mp4")));
        assert!(!needs_ffmpeg_conversion(Path::new("audio.wav")));
        assert!(!needs_ffmpeg_conversion(Path::new("audio.mp3")));
        assert!(!needs_ffmpeg_conversion(Path::new("audio.flac")));
        assert!(!needs_ffmpeg_conversion(Path::new("audio.ogg")));
        assert!(!needs_ffmpeg_conversion(Path::new("audio.aac")));
        assert!(!needs_ffmpeg_conversion(Path::new("audio.m4a")));
        // No extension
        assert!(!needs_ffmpeg_conversion(Path::new("noext")));
    }
}
