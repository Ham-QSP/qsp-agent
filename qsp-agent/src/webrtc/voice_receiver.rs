/*
This program is free software: you can redistribute it and/or modify
it under the terms of the GNU General Public License as published by
the Free Software Foundation, either version 3 of the License,
or (at your option) any later version.

This program is distributed in the hope that it will be useful, but
WITHOUT ANY WARRANTY; without even the implied warranty of
MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the GNU
General Public License for more details.

You should have received a copy of the GNU General Public License
along with this program. If not, see <https://www.gnu.org/licenses/>
 */

//! The voice of a client: from its WebRTC audio track to the rig, while the client is on the air.

use std::sync::Arc;

use anyhow::Result;
use rtc::peer_connection::configuration::media_engine::MIME_TYPE_OPUS;
use tokio::sync::watch;
use tracing::{debug, error, warn};
use uuid::Uuid;
use webrtc::media_stream::track_remote::{TrackRemote, TrackRemoteEvent};

use crate::hardware::transceiver::transceiver_manager::TransceiverManager;

/// The longest Opus packet: 120 ms at 48 kHz.
const MAX_PACKET_SAMPLES: usize = 5760;
/// What is made up for at most when packets are lost: 200 ms, all the playout holds. Beyond, the voice goes on from
/// the packet received.
const MAX_CONCEALED_SAMPLES: usize = 9600;
/// A packet behind the last one by less than this is late, or comes twice. Beyond, the client counts anew.
const LATE_PACKETS: u16 = 100;

/// Reads a track nobody listens to, until it ends: webrtc must not keep its packets.
pub async fn drain(track: Arc<dyn TrackRemote>) {
    while track.poll().await.is_some() {}
}

/// Plays the voice of a client allowed to transmit while it is on the air, until its track ends. The manager decides:
/// off the air, nothing is even decoded.
pub async fn play_voice(
    track: Arc<dyn TrackRemote>,
    client: Uuid,
    transceiver: watch::Receiver<Option<Arc<TransceiverManager>>>,
) {
    let mut voice = match Voice::new() {
        Ok(voice) => voice,
        Err(error) => {
            error!("The voice of the client {client} is not played: {error}");
            return drain(track).await;
        }
    };
    let mut source = None;
    while let Some(event) = track.poll().await {
        let TrackRemoteEvent::OnRtpPacket(packet) = event else {
            continue;
        };
        if source != Some(packet.header.ssrc) {
            source = Some(packet.header.ssrc);
            let codec = track.codec(packet.header.ssrc).await;
            if let Some(codec) =
                codec.filter(|codec| !codec.mime_type.eq_ignore_ascii_case(MIME_TYPE_OPUS))
            {
                warn!(
                    "The voice of the client {client} is not played: {}",
                    codec.mime_type
                );
                return drain(track).await;
            }
        }
        let Some(manager) = transceiver.borrow().clone() else {
            continue;
        };
        let Some(current) = manager.voice_on_the_air(client) else {
            continue;
        };
        let header = &packet.header;
        let samples = voice.decode(
            (current, header.ssrc),
            header.sequence_number,
            &packet.payload,
        );
        manager.play_voice(client, current, &samples);
    }
    debug!("The audio track of the client {client} ended");
}

/// The voice of a client, one transmission after the other.
struct Voice {
    decoder: VoiceDecoder,
    /// The transmission and the source (SSRC) of the last packet.
    from: Option<(u64, u32)>,
}

impl Voice {
    fn new() -> Result<Self> {
        Ok(Self {
            decoder: VoiceDecoder::new()?,
            from: None,
        })
    }

    /// The sound of a packet, which owes nothing to another transmission, nor to another source.
    fn decode(&mut self, from: (u64, u32), sequence: u16, payload: &[u8]) -> Vec<f32> {
        if self.from.replace(from) != Some(from) {
            self.decoder.restart();
        }
        self.decoder.decode(sequence, payload)
    }
}

/// Decodes the Opus packets of a voice into mono samples at 48 kHz. Nothing in the packets is trusted.
pub struct VoiceDecoder {
    /// Mono: Opus mixes the channels of a stereo packet itself.
    decoder: opus::Decoder,
    /// The sequence number of the last packet decoded.
    last: Option<u16>,
    buffer: Box<[f32]>,
}

impl VoiceDecoder {
    pub fn new() -> Result<Self> {
        Ok(Self {
            decoder: opus::Decoder::new(48000, opus::Channels::Mono)?,
            last: None,
            buffer: vec![0.0; MAX_PACKET_SAMPLES].into(),
        })
    }

    /// The sound of this packet, after what is made up for the few lost before it. Empty for a packet that comes
    /// twice or too late.
    pub fn decode(&mut self, sequence: u16, payload: &[u8]) -> Vec<f32> {
        let mut samples = Vec::new();
        if let Some(last) = self.last {
            let ahead = sequence.wrapping_sub(last);
            if ahead == 0 || last.wrapping_sub(sequence) < LATE_PACKETS {
                return samples;
            }
            let missing = usize::from(ahead) - 1;
            let duration = self.last_duration();
            if duration == 0 || missing * duration > MAX_CONCEALED_SAMPLES {
                self.restart();
            } else {
                for lost in 1..=missing {
                    // The packet that follows a lost one may hold a copy of it, of a lower quality
                    let copy = if lost == missing { payload } else { &[] };
                    self.conceal(copy, &mut samples);
                }
            }
        }
        self.last = Some(sequence);

        // An empty payload would ask Opus to make up for as much as the buffer holds
        let decoded = (!payload.is_empty())
            .then(|| self.decoder.decode_float(payload, &mut self.buffer, false))
            .and_then(Result::ok);
        match decoded {
            Some(count) => self.take(count, &mut samples),
            None => self.conceal(&[], &mut samples),
        }
        samples
    }

    /// Forgets the voice before: what follows owes it nothing.
    pub fn restart(&mut self) {
        let _ = self.decoder.reset_state();
        self.last = None;
    }

    /// The samples of the last packet, 0 before the first one.
    fn last_duration(&mut self) -> usize {
        let samples = self.decoder.get_last_packet_duration().unwrap_or(0) as usize;
        samples.min(MAX_PACKET_SAMPLES)
    }

    /// Makes up for one packet, as long as the last one, with the copy of it in the packet that follows if any.
    fn conceal(&mut self, following: &[u8], samples: &mut Vec<f32>) {
        let duration = self.last_duration();
        if duration == 0 {
            return;
        }
        let buffer = &mut self.buffer[..duration];
        let with_copy = !following.is_empty();
        let concealed = match self.decoder.decode_float(following, buffer, with_copy) {
            Err(_) if with_copy => self.decoder.decode_float(&[], buffer, false),
            concealed => concealed,
        };
        if let Ok(count) = concealed {
            self.take(count, samples);
        }
    }

    fn take(&self, count: usize, samples: &mut Vec<f32>) {
        let decoded = &self.buffer[..count.min(self.buffer.len())];
        samples.extend(decoded.iter().map(|sample| match sample.is_finite() {
            true => sample.clamp(-1.0, 1.0),
            false => 0.0,
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::test_voice::{loudness_at, tone_packets};

    /// The samples of a packet of 20 ms.
    const PACKET: usize = 960;

    fn decoder() -> VoiceDecoder {
        VoiceDecoder::new().unwrap()
    }

    /// The packets from this sequence number on, one after the other.
    fn numbered(first: u16, packets: &[Vec<u8>]) -> Vec<(u16, &[u8])> {
        packets
            .iter()
            .enumerate()
            .map(|(i, packet)| (first.wrapping_add(i as u16), packet.as_slice()))
            .collect()
    }

    fn decode_all(decoder: &mut VoiceDecoder, packets: &[(u16, &[u8])]) -> Vec<f32> {
        packets
            .iter()
            .flat_map(|(sequence, packet)| decoder.decode(*sequence, packet))
            .collect()
    }

    #[test]
    fn a_packet_gives_its_sound() {
        let packets = tone_packets(1000.0, 20, 1);
        let samples = decode_all(&mut decoder(), &numbered(7, &packets));

        assert_eq!(samples.len(), 20 * PACKET);
        assert!(loudness_at(1000.0, &samples) > 0.1);
        assert!(loudness_at(2000.0, &samples) < 0.01);
    }

    #[test]
    fn a_stereo_packet_is_decoded_to_mono() {
        let packets = tone_packets(1000.0, 20, 2);
        assert_eq!(
            opus::packet::get_nb_channels(&packets[10]).unwrap(),
            opus::Channels::Stereo
        );
        let samples = decode_all(&mut decoder(), &numbered(0, &packets));

        assert_eq!(samples.len(), 20 * PACKET);
        assert!(loudness_at(1000.0, &samples) > 0.1);
    }

    #[test]
    fn a_lost_packet_is_made_up_for() {
        for lost in 1..=4 {
            let packets = tone_packets(1000.0, 20, 1);
            let mut received = numbered(100, &packets);
            received.drain(10..10 + lost);

            let samples = decode_all(&mut decoder(), &received);

            assert_eq!(samples.len(), 20 * PACKET, "{lost} lost");
            // Not with silence
            let made_up = &samples[10 * PACKET..11 * PACKET];
            assert!(loudness_at(1000.0, made_up) > 0.05, "{lost} lost");
        }
    }

    #[test]
    fn a_packet_that_comes_twice_or_late_is_ignored() {
        let packets = tone_packets(1000.0, 4, 1);
        let mut decoder = decoder();
        assert_eq!(decoder.decode(10, &packets[0]).len(), PACKET);
        assert!(decoder.decode(10, &packets[0]).is_empty());
        // 11 comes after 12
        assert_eq!(decoder.decode(12, &packets[2]).len(), 2 * PACKET);
        assert!(decoder.decode(11, &packets[1]).is_empty());
        assert_eq!(decoder.decode(13, &packets[3]).len(), PACKET);
    }

    #[test]
    fn the_sequence_goes_on_after_65535() {
        let packets = tone_packets(1000.0, 6, 1);
        let mut decoder = decoder();
        for (sequence, packet) in numbered(65533, &packets) {
            assert_eq!(decoder.decode(sequence, packet).len(), PACKET, "{sequence}");
        }
        assert!(decoder.decode(65535, &packets[2]).is_empty());
        // One lost across the end
        let mut decoder = self::decoder();
        assert_eq!(decoder.decode(65535, &packets[0]).len(), PACKET);
        assert_eq!(decoder.decode(1, &packets[2]).len(), 2 * PACKET);
    }

    /// The numbers of the packets go on while the client is off the air: its first packet back is no loss.
    #[test]
    fn a_transmission_and_a_source_owe_nothing_to_the_one_before() {
        let first = tone_packets(1000.0, 10, 1);
        let next = tone_packets(400.0, 10, 1);
        let alone = decode_all(&mut decoder(), &numbered(0, &next));
        for (from, sequence) in [((2, 7), 13), ((2, 7), 5), ((1, 8), 13), ((1, 8), 9)] {
            let mut voice = Voice::new().unwrap();
            for (sequence, packet) in numbered(0, &first) {
                assert_eq!(voice.decode((1, 7), sequence, packet).len(), PACKET);
            }
            let heard: Vec<f32> = numbered(sequence, &next)
                .into_iter()
                .flat_map(|(sequence, packet)| voice.decode(from, sequence, packet))
                .collect();
            assert_eq!(heard, alone, "{from:?} at {sequence}");
        }
    }

    /// A sound that starts in the packet lost cannot be guessed from those before it.
    #[test]
    fn the_packet_that_follows_a_lost_one_brings_its_copy() {
        let mut encoder =
            opus::Encoder::new(48_000, opus::Channels::Mono, opus::Application::Voip).unwrap();
        encoder.set_inband_fec(true).unwrap();
        encoder.set_packet_loss_perc(30).unwrap();
        encoder.set_bitrate(opus::Bitrate::Bits(24_000)).unwrap();
        let packets: Vec<Vec<u8>> = (0..40)
            .map(|packet| {
                let tone = if packet < 20 { 300.0 } else { 900.0 };
                let samples: Vec<f32> = (packet * PACKET..(packet + 1) * PACKET)
                    .map(|n| {
                        (std::f64::consts::TAU * tone * n as f64 / 48_000.0).sin() as f32 * 0.5
                    })
                    .collect();
                encoder.encode_vec_float(&samples, 1275).unwrap()
            })
            .collect();
        let mut received = numbered(0, &packets);
        received.remove(21);

        let samples = decode_all(&mut decoder(), &received[..22]);
        let made_up = &samples[21 * PACKET..22 * PACKET];
        // As if it had not been lost
        let whole = decode_all(&mut decoder(), &numbered(0, &packets));
        let sent = &whole[21 * PACKET..22 * PACKET];
        let difference: f32 = made_up.iter().zip(sent).map(|(a, b)| (a - b).powi(2)).sum();
        let energy: f32 = sent.iter().map(|a| a * a).sum();
        assert!(difference < 0.1 * energy, "{}", difference / energy);
    }

    #[test]
    fn a_long_gap_is_not_made_up_for() {
        let packets = tone_packets(1000.0, 3, 1);
        for jump in [12, 13, 50, 5_000, 32_767, 32_768, 40_000, 65_400] {
            let mut decoder = decoder();
            assert_eq!(decoder.decode(500, &packets[0]).len(), PACKET);
            let next = 500u16.wrapping_add(jump);

            assert_eq!(decoder.decode(next, &packets[1]).len(), PACKET, "{jump}");

            // And the voice goes on from there
            let next = next.wrapping_add(1);
            assert_eq!(decoder.decode(next, &packets[2]).len(), PACKET, "{jump}");
        }
    }

    /// Frames of 120 ms, and gaps: what a packet gives is bounded all the same.
    #[test]
    fn a_packet_never_gives_much_more_than_the_buffer_holds() {
        // Six CELT frames of 20 ms, all empty: code 3, constant size
        let long = [0b1111_1011, 6];
        let mut decoder = decoder();
        assert_eq!(decoder.decode(0, &long).len(), 5760);
        for sequence in (2..2000).step_by(2) {
            assert!(decoder.decode(sequence, &long).len() <= 9600 + 5760);
        }
    }

    #[test]
    fn a_malformed_packet_never_stops_the_voice() {
        let packets = tone_packets(1000.0, 60, 1);
        let malformed: [Vec<u8>; 8] = [
            vec![],
            vec![0xff],
            // More frames than 120 ms, then none
            vec![0b1111_1011, 0x3f],
            vec![0b1111_1011, 0],
            // A size that goes beyond the packet
            vec![0b0000_0010, 0xff, 0xff],
            vec![0xff; 65_000],
            vec![0; 65_000],
            (0..1500u32).map(|n| (n * 7919 % 251) as u8).collect(),
        ];
        let mut decoder = decoder();
        let mut sequence = 65_500u16;
        for bad in &malformed {
            for packet in &packets[..5] {
                assert_eq!(decoder.decode(sequence, packet).len(), PACKET);
                sequence = sequence.wrapping_add(1);
            }
            let samples = decoder.decode(sequence, bad);
            assert!(samples.len() <= 9600 + 5760);
            assert!(samples.iter().all(|sample| sample.abs() <= 1.0));
            sequence = sequence.wrapping_add(1);
        }
        let samples = decode_all(&mut decoder, &numbered(sequence, &packets));
        assert!(loudness_at(1000.0, &samples[10 * PACKET..]) > 0.1);
    }

    /// The same noise each time: only what the samples and their number are is checked.
    #[test]
    fn noise_gives_bounded_samples() {
        let mut random = fastrand::Rng::with_seed(7);
        let mut decoder = decoder();
        for _ in 0..5_000 {
            let payload: Vec<u8> = (0..random.usize(..200)).map(|_| random.u8(..)).collect();
            let samples = decoder.decode(random.u16(..), &payload);
            assert!(samples.len() <= 9600 + 5760);
            assert!(samples.iter().all(|sample| sample.abs() <= 1.0));
        }
    }
}
