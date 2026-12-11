//! A minimal FLV writer for the PS5's H.264, used to hand video to ffmpeg
//! together with the time each frame arrived.
//!
//! Raw H.264 carries no timestamps, so ffmpeg used to stamp frames with the
//! time it read them. It reads in chunks, so several frames shared a stamp:
//! ffmpeg then dropped some and duplicated others, and the stream froze and
//! skipped on Facebook. FLV gives every frame its own millisecond timestamp.

use crate::h264;

const NAL_IDR: u8 = 5;
const NAL_SPS: u8 = 7;
const NAL_PPS: u8 = 8;
const NAL_AUD: u8 = 9;

/// The FLV file header for a video-only stream, plus PreviousTagSize0.
pub fn header() -> Vec<u8> {
    vec![b'F', b'L', b'V', 1, 0x01, 0, 0, 0, 9, 0, 0, 0, 0]
}

#[derive(Default)]
pub struct VideoWriter {
    /// SPS and PPS of the last sequence header written.
    config: Option<(Vec<u8>, Vec<u8>)>,
    last_ms: u32,
}

impl VideoWriter {
    /// One Annex B access unit (start-code separated NAL units) arriving `ms`
    /// milliseconds into the stream → FLV tags. When the frame carries a new
    /// SPS/PPS, an AVC sequence header goes first. Empty if the frame has no
    /// picture data and no new parameter sets.
    pub fn frame(&mut self, annexb: &[u8], ms: u32) -> Vec<u8> {
        // FLV timestamps must never go backwards.
        let ms = ms.max(self.last_ms);
        self.last_ms = ms;

        let (mut sps, mut pps) = (None, None);
        let mut keyframe = false;
        let mut payload = Vec::with_capacity(annexb.len() + 16);
        for nal in h264::nal_units(annexb) {
            let Some(&first) = nal.first() else { continue };
            match first & 0x1f {
                NAL_SPS => sps = Some(nal.to_vec()),
                NAL_PPS => pps = Some(nal.to_vec()),
                NAL_AUD => {}
                t => {
                    keyframe |= t == NAL_IDR;
                    payload.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                    payload.extend_from_slice(nal);
                }
            }
        }

        let mut out = Vec::new();
        if let (Some(sps), Some(pps)) = (sps, pps) {
            if sps.len() >= 4 && self.config.as_ref() != Some(&(sps.clone(), pps.clone())) {
                // AVCDecoderConfigurationRecord (ISO 14496-15).
                let mut rec = vec![1, sps[1], sps[2], sps[3], 0xff, 0xe1];
                rec.extend_from_slice(&(sps.len() as u16).to_be_bytes());
                rec.extend_from_slice(&sps);
                rec.push(1);
                rec.extend_from_slice(&(pps.len() as u16).to_be_bytes());
                rec.extend_from_slice(&pps);
                write_tag(&mut out, ms, 0x17, 0, &rec);
                self.config = Some((sps, pps));
            }
        }
        // Frames before the first sequence header can't be decoded.
        if !payload.is_empty() && self.config.is_some() {
            write_tag(&mut out, ms, if keyframe { 0x17 } else { 0x27 }, 1, &payload);
        }
        out
    }
}

/// A video tag: codec byte (frame type << 4 | 7 = AVC), AVC packet type
/// (0 = sequence header, 1 = NAL units), composition time 0 (the PS5 sends
/// no B-frames), then the data and the PreviousTagSize trailer.
fn write_tag(out: &mut Vec<u8>, ms: u32, codec: u8, packet_type: u8, data: &[u8]) {
    let size = data.len() as u32 + 5;
    out.push(9); // video
    out.extend_from_slice(&size.to_be_bytes()[1..]);
    out.extend_from_slice(&ms.to_be_bytes()[1..]);
    out.push((ms >> 24) as u8);
    out.extend_from_slice(&[0, 0, 0]); // stream id
    out.extend_from_slice(&[codec, packet_type, 0, 0, 0]);
    out.extend_from_slice(data);
    out.extend_from_slice(&(size + 11).to_be_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPS: &[u8] = &[0x67, 0x64, 0x00, 0x2a, 0xac, 0xd9];
    const PPS: &[u8] = &[0x68, 0xeb, 0xe3, 0xcb];

    fn annexb(nals: &[&[u8]]) -> Vec<u8> {
        nals.iter().flat_map(|n| [&[0, 0, 0, 1][..], n].concat()).collect()
    }

    #[test]
    fn keyframe_gets_sequence_header_then_frame_with_its_timestamp() {
        let mut w = VideoWriter::default();
        let idr: &[u8] = &[0x65, 0x88, 0x84];
        let tags = w.frame(&annexb(&[&[0x09, 0xf0], SPS, PPS, idr]), 0x0102_0304);
        // Sequence header tag.
        assert_eq!(tags[0], 9);
        assert_eq!(&tags[4..8], &[0x02, 0x03, 0x04, 0x01]); // 24-bit time + extension byte
        assert_eq!(&tags[11..13], &[0x17, 0]);
        assert_eq!(&tags[16..22], &[1, 0x64, 0x00, 0x2a, 0xff, 0xe1]);
        let seq_size = u32::from_be_bytes([0, tags[1], tags[2], tags[3]]) as usize;
        let next = 11 + seq_size + 4;
        assert_eq!(u32::from_be_bytes(tags[next - 4..next].try_into().unwrap()) as usize, 11 + seq_size);
        // Frame tag: keyframe, NAL units, length-prefixed IDR only (AUD dropped).
        assert_eq!(&tags[next + 11..next + 13], &[0x17, 1]);
        assert_eq!(&tags[next + 16..next + 20], &[0, 0, 0, 3]);
        assert_eq!(&tags[next + 20..next + 23], idr);
    }

    #[test]
    fn same_parameter_sets_are_not_repeated_and_time_never_goes_back() {
        let mut w = VideoWriter::default();
        w.frame(&annexb(&[SPS, PPS, &[0x65, 1]]), 100);
        let p = w.frame(&annexb(&[SPS, PPS, &[0x41, 2]]), 90);
        assert_eq!(&p[11..13], &[0x27, 1], "only a frame tag, marked inter");
        assert_eq!(&p[4..7], &[0, 0, 100], "clamped to the previous time");
    }

    #[test]
    fn frames_before_parameter_sets_are_skipped() {
        let mut w = VideoWriter::default();
        assert!(w.frame(&annexb(&[&[0x41, 2]]), 5).is_empty());
    }
}
