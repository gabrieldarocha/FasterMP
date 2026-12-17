//! A station's sound: MP3 in, one Opus stream out.
//!
//! The stream's MP3 frames decode with `nanomp3-core` (a pure Rust port of
//! minimp3, MIT or Apache-2.0), are mixed down to mono, resampled to 48 kHz and
//! put through the station's volume. The encoder makes 20 ms Opus packets for
//! general audio at [`BITRATE`], each no longer than a compact voice frame
//! carries, as player voice goes.

use nanomp3_core::{Decoder, MAX_SAMPLES_PER_FRAME};
use opus_pure::{Application, OpusEncoder};

/// The rate the station's Opus stream runs at.
pub const RATE: u32 = 48_000;
/// Samples in one 20 ms frame.
pub const FRAME: usize = (RATE / 50) as usize;
/// The station's bit rate: music in mono at about what a phone call on the
/// internet takes. About 100 bytes a frame.
pub const BITRATE: i32 = 40_000;
/// MP3 kept ahead of the decoder, so it never decodes a frame cut off at the
/// end of what has come (it would skip it as junk).
const LOOKAHEAD: usize = 16 * 1024;

/// MP3 bytes in, 48 kHz mono samples out.
pub struct Mp3 {
    decoder: Decoder,
    input: Vec<u8>,
    pcm: Box<[f32; MAX_SAMPLES_PER_FRAME]>,
    resampler: Resampler,
    volume: f32,
}

impl Mp3 {
    /// `volume` from 0 to 1.
    pub fn new(volume: f32) -> Self {
        Self {
            decoder: Decoder::new(),
            input: Vec::with_capacity(LOOKAHEAD * 2),
            pcm: Box::new([0.0; MAX_SAMPLES_PER_FRAME]),
            resampler: Resampler::default(),
            volume: if volume.is_finite() { volume.clamp(0.0, 1.0) } else { 0.0 },
        }
    }

    /// Takes `bytes` of the stream; the samples they finish go to `out`.
    /// With `end`, what is left is decoded too (a file, not a live stream).
    pub fn push(&mut self, bytes: &[u8], end: bool, out: &mut Vec<f32>) {
        self.input.extend_from_slice(bytes);
        let mut at = 0;
        while self.input.len() - at > if end { 0 } else { LOOKAHEAD } {
            let (used, result) = self.decoder.decode(&self.input[at..], &mut self.pcm[..]);
            if used == 0 {
                break;
            }
            at += used;
            match result {
                Ok(info) if info.samples_produced > 0 => {
                    let ch = usize::from(info.channels.num());
                    let samples = &self.pcm[..info.samples_produced * ch];
                    for frame in samples.chunks_exact(ch) {
                        let mono = frame.iter().sum::<f32>() / ch as f32;
                        self.resampler.push(mono * self.volume, info.sample_rate, out);
                    }
                }
                // A frame needing earlier ones (just after joining the
                // stream), a broken one or junk: the next ones decode.
                Ok(_) | Err(_) => {}
            }
        }
        self.input.drain(..at);
    }
}

/// Linear interpolation from the stream's rate to [`RATE`]. A change of rate
/// mid-stream starts it again.
#[derive(Default)]
pub struct Resampler {
    from: u32,
    /// Where the next output sample falls after `last`, in input samples.
    at: f64,
    last: f32,
}

impl Resampler {
    pub fn push(&mut self, sample: f32, from: u32, out: &mut Vec<f32>) {
        let sample = if sample.is_finite() { sample.clamp(-1.0, 1.0) } else { 0.0 };
        if from == 0 {
            return;
        }
        if from != self.from {
            *self = Self { from, at: 0.0, last: sample };
            out.push(sample);
            self.at = f64::from(from) / f64::from(RATE);
            return;
        }
        let step = f64::from(from) / f64::from(RATE);
        // Output samples fall between `last` (0) and `sample` (1).
        while self.at <= 1.0 {
            let t = self.at as f32;
            out.push(self.last + (sample - self.last) * t);
            self.at += step;
        }
        self.at -= 1.0;
        self.last = sample;
    }
}

/// The station's Opus encoder.
pub struct Encoder(OpusEncoder);

impl Encoder {
    pub fn new() -> Result<Self, String> {
        let mut e = OpusEncoder::new(RATE as i32, 1, Application::Audio).map_err(|e| format!("Opus: {e:?}"))?;
        e.bitrate_bps = BITRATE;
        Ok(Self(e))
    }

    /// One 20 ms packet of `pcm` ([`FRAME`] samples).
    pub fn frame(&mut self, pcm: &[f32]) -> Option<Vec<u8>> {
        if pcm.len() != FRAME {
            return None;
        }
        let mut packet = [0u8; larp_net::proto::MAX_OPUS_VOICE];
        match self.0.encode(pcm, FRAME, &mut packet) {
            Ok(n) if n > 0 => Some(packet[..n].to_vec()),
            _ => None,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use opus_pure::OpusDecoder;

    /// `frames` MPEG-1 Layer III frames of silence at 44.1 kHz, 128 kbit/s,
    /// stereo, made here: a header and side information of zeros (no main
    /// data, every granule empty), padded to the frame's length. Not anyone's
    /// recording: there is none in the repository.
    pub(crate) fn silent_mp3(frames: usize) -> Vec<u8> {
        // 1111 1111 1111 1011: sync, MPEG-1, Layer III, no CRC;
        // 1001 0000: 128 kbit/s, 44.1 kHz, no padding; 0x00: stereo.
        let header = [0xFF, 0xFB, 0x90, 0x00];
        let len = 144 * 128_000 / 44_100; // 417 bytes
        let mut out = Vec::new();
        // Junk before the first frame, as a stream joined midway has.
        out.extend_from_slice(b"ID3junk");
        for _ in 0..frames {
            out.extend_from_slice(&header);
            out.resize(out.len() + len - header.len(), 0);
        }
        out
    }

    #[test]
    fn mp3_decodes_to_48k_mono_in_step_with_its_length() {
        let frames = 40; // 40 x 1152 samples: about 1.04 s
        let bytes = silent_mp3(frames);
        let mut mp3 = Mp3::new(0.8);
        let mut out = Vec::new();
        // As a stream comes: in pieces of any size.
        for piece in bytes.chunks(333) {
            mp3.push(piece, false, &mut out);
        }
        // Held back while less than the lookahead has come; the rest at the end.
        let before_end = out.len();
        mp3.push(&[], true, &mut out);
        assert!(out.len() > before_end);
        let seconds = out.len() as f64 / f64::from(RATE);
        let expected = (frames * 1152) as f64 / 44_100.0;
        // The decoder may hold back or drop a frame at either end.
        assert!((seconds - expected).abs() < 3.0 * 1152.0 / 44_100.0, "{seconds} s for {expected} s");
        assert!(out.iter().all(|s| s.abs() < 1e-6), "silence decodes to silence");
    }

    #[test]
    fn junk_is_skipped_and_nothing_breaks() {
        let mut mp3 = Mp3::new(1.0);
        let mut out = Vec::new();
        let noise: Vec<u8> = (0..60_000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
        mp3.push(&noise, false, &mut out);
        mp3.push(&[], true, &mut out);
        assert!(out.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
    }

    #[test]
    fn resampling_keeps_the_rate_and_the_tone() {
        let mut r = Resampler::default();
        let mut out = Vec::new();
        let (from, hz) = (44_100u32, 440.0f64);
        for i in 0..44_100 {
            r.push((2.0 * std::f64::consts::PI * hz * f64::from(i) / f64::from(from)).sin() as f32 * 0.5, from, &mut out);
        }
        // One second in, one second out.
        assert!((out.len() as i64 - i64::from(RATE)).abs() <= 2, "{} samples", out.len());
        // Still 440 Hz: zero crossings twice a cycle.
        let crossings = out.windows(2).filter(|w| w[0] <= 0.0 && w[1] > 0.0).count();
        assert!((crossings as i64 - 440).abs() <= 1, "{crossings}");
        // The same rate passes through unchanged.
        let mut same = Resampler::default();
        let mut o = Vec::new();
        for i in 0..100 {
            same.push(i as f32 / 100.0, RATE, &mut o);
        }
        assert_eq!(o.len(), 100);
        assert!((o[50] - 0.5).abs() < 1e-6);
    }

    /// Decode, then encode: the station's tone goes through Opus as players
    /// decode it, in packets a compact voice frame carries.
    #[test]
    fn decoded_audio_encodes_to_packets_players_decode() {
        // The MP3 part (silence) and then a tone at 48 kHz, as `Mp3` gives them.
        let mut pcm = Vec::new();
        let mut mp3 = Mp3::new(1.0);
        mp3.push(&silent_mp3(20), true, &mut pcm);
        let silent = pcm.len();
        for i in 0..RATE as usize {
            pcm.push((2.0 * std::f32::consts::PI * 1000.0 * i as f32 / RATE as f32).sin() * 0.4);
        }
        let mut enc = Encoder::new().unwrap();
        let mut dec = OpusDecoder::new(RATE as i32, 1).unwrap();
        let mut back = Vec::new();
        let mut bytes = 0;
        let mut packets = 0;
        for frame in pcm.chunks_exact(FRAME) {
            let packet = enc.frame(frame).expect("a packet a frame");
            assert!((1..=larp_net::proto::MAX_OPUS_VOICE).contains(&packet.len()));
            // What a player's game reads from the wire.
            let wire = larp_net::proto::encode_station_audio(packets as u32, &packet);
            let (_, opus) = larp_net::proto::decode_station_audio(&wire).unwrap();
            let mut out = [0f32; FRAME];
            assert_eq!(dec.decode(opus, FRAME, &mut out).unwrap(), FRAME);
            back.extend_from_slice(&out);
            bytes += packet.len();
            packets += 1;
        }
        assert!(enc.frame(&pcm[..FRAME - 1]).is_none(), "only whole frames");
        // About the bit rate asked for (packets sized for 40 kbit/s).
        let kbit = bytes as f64 * 8.0 / (packets as f64 * 0.02) / 1000.0;
        assert!((20.0..=60.0).contains(&kbit), "{kbit} kbit/s");
        // The silence stays quiet; the tone comes back at about its level.
        let rms = |s: &[f32]| (s.iter().map(|x| x * x).sum::<f32>() / s.len() as f32).sqrt();
        assert!(rms(&back[..silent.saturating_sub(FRAME)]) < 0.01);
        let tone = &back[silent + RATE as usize / 4..silent + RATE as usize * 3 / 4];
        let level = rms(tone);
        assert!((0.2..0.4).contains(&level), "tone level {level}");
        let crossings = tone.windows(2).filter(|w| w[0] <= 0.0 && w[1] > 0.0).count();
        assert!((crossings as i64 - 500).abs() <= 3, "1 kHz over half a second: {crossings}");
        // Volume scales what comes out of the MP3 part.
        assert_eq!(Mp3::new(2.0).volume, 1.0);
        assert_eq!(Mp3::new(f32::NAN).volume, 0.0);
    }
}
