//! Opus at 48 kHz stereo, 10 ms frames, tuned for low delay.

use anyhow::Result;
use om_proto::{AUDIO_CHANNELS, AUDIO_FRAME_SAMPLES, AUDIO_SAMPLE_RATE};

/// Interleaved stereo samples in one 10 ms frame.
pub const FRAME_LEN: usize = AUDIO_FRAME_SAMPLES * AUDIO_CHANNELS;

pub struct OpusEncoder {
    enc: opus::Encoder,
    out: Vec<u8>,
}

impl OpusEncoder {
    pub fn new(bitrate_bps: i32) -> Result<Self> {
        let mut enc = opus::Encoder::new(AUDIO_SAMPLE_RATE, opus::Channels::Stereo, opus::Application::LowDelay)?;
        enc.set_bitrate(opus::Bitrate::Bits(bitrate_bps))?;
        Ok(Self { enc, out: vec![0; 4000] })
    }

    /// Change the target bitrate on the fly (takes effect on the next frame).
    pub fn set_bitrate(&mut self, bitrate_bps: i32) -> Result<()> {
        self.enc.set_bitrate(opus::Bitrate::Bits(bitrate_bps))?;
        Ok(())
    }

    /// Encode one 10 ms interleaved stereo frame.
    pub fn encode(&mut self, pcm: &[f32]) -> Result<&[u8]> {
        debug_assert_eq!(pcm.len(), FRAME_LEN);
        let n = self.enc.encode_float(pcm, &mut self.out)?;
        Ok(&self.out[..n])
    }
}

pub struct OpusDecoder {
    dec: opus::Decoder,
    out: Vec<f32>,
}

impl OpusDecoder {
    pub fn new() -> Result<Self> {
        Ok(Self { dec: opus::Decoder::new(AUDIO_SAMPLE_RATE, opus::Channels::Stereo)?, out: vec![0.0; FRAME_LEN * 6] })
    }

    /// Decode a packet, or `None` to synthesise a lost one (packet loss concealment).
    pub fn decode(&mut self, packet: Option<&[u8]>) -> Result<&[f32]> {
        let n = match packet {
            Some(p) => self.dec.decode_float(p, &mut self.out, false)?,
            None => {
                let frame = &mut self.out[..FRAME_LEN];
                self.dec.decode_float(&[], frame, false)?
            }
        };
        Ok(&self.out[..n * AUDIO_CHANNELS])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_sine() {
        let mut enc = OpusEncoder::new(128_000).unwrap();
        let mut dec = OpusDecoder::new().unwrap();
        let mut energy = 0.0f32;
        for f in 0..20 {
            let pcm: Vec<f32> = (0..AUDIO_FRAME_SAMPLES)
                .flat_map(|i| {
                    let t = (f * AUDIO_FRAME_SAMPLES + i) as f32 / AUDIO_SAMPLE_RATE as f32;
                    let s = (t * 440.0 * std::f32::consts::TAU).sin() * 0.5;
                    [s, s]
                })
                .collect();
            let pkt = enc.encode(&pcm).unwrap().to_vec();
            let out = dec.decode(Some(&pkt)).unwrap();
            assert_eq!(out.len(), FRAME_LEN);
            if f > 5 {
                energy += out.iter().map(|s| s * s).sum::<f32>();
            }
        }
        assert!(energy > 100.0, "decoded audio is silent ({energy})");
        assert_eq!(dec.decode(None).unwrap().len(), FRAME_LEN);
    }
}
