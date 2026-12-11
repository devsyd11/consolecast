//! Just enough H.264 parsing to read the picture size from an SPS, so the
//! app can confirm the PS5 really is sending 1920×1080.

/// Returns (width, height) from the first SPS found in an Annex-B buffer.
pub fn sps_resolution(annexb: &[u8]) -> Option<(u32, u32)> {
    for nal in nal_units(annexb) {
        if !nal.is_empty() && nal[0] & 0x1f == 7 {
            return parse_sps(&unescape(&nal[1..]));
        }
    }
    None
}

/// True if the buffer contains an IDR slice.
#[cfg(test)]
pub fn has_idr(annexb: &[u8]) -> bool {
    nal_units(annexb).any(|n| !n.is_empty() && n[0] & 0x1f == 5)
}

/// True if a decoder can start cleanly from this frame: an IDR slice, an
/// all-intra (I) slice, or a recovery-point SEI. The PS5 often sends its
/// keyframes as plain I slices rather than IDR, so checking IDR alone made
/// the preview wait forever.
pub fn is_keyframe(annexb: &[u8]) -> bool {
    nal_units(annexb).any(|n| match n.first().map(|b| b & 0x1f) {
        Some(5) => true,
        Some(1) => slice_type(&n[1..]).is_some_and(|t| t % 5 == 2 || t % 5 == 4),
        Some(6) => has_recovery_point(&unescape(&n[1..])),
        _ => false,
    })
}

/// True if the buffer carries an SPS.
pub fn has_sps(annexb: &[u8]) -> bool {
    nal_units(annexb).any(|n| !n.is_empty() && n[0] & 0x1f == 7)
}

/// The SPS and PPS NAL units of a buffer, re-emitted with start codes, so a
/// decoder that joins later (e.g. the Facebook encoder started mid-session)
/// can be primed with them.
pub fn param_sets(annexb: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut sps = false;
    for n in nal_units(annexb) {
        match n.first().map(|b| b & 0x1f) {
            Some(7) => sps = true,
            Some(8) => {}
            _ => continue,
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(n);
    }
    sps.then_some(out)
}

/// Short human-readable list of the NAL units in a buffer, for the log,
/// e.g. "SPS PPS I-slice" or "SEI P-slice".
pub fn describe(annexb: &[u8]) -> String {
    let parts: Vec<String> = nal_units(annexb)
        .filter(|n| !n.is_empty())
        .map(|n| match n[0] & 0x1f {
            1 => match slice_type(&n[1..]).map(|t| t % 5) {
                Some(0) => "P-slice".into(),
                Some(1) => "B-slice".into(),
                Some(2) => "I-slice".into(),
                Some(3) => "SP-slice".into(),
                Some(4) => "SI-slice".into(),
                _ => "slice?".into(),
            },
            5 => "IDR".into(),
            6 if has_recovery_point(&unescape(&n[1..])) => "SEI(recovery)".into(),
            6 => "SEI".into(),
            7 => "SPS".into(),
            8 => "PPS".into(),
            9 => "AUD".into(),
            t => format!("nal{t}"),
        })
        .collect();
    if parts.is_empty() { "empty".into() } else { parts.join(" ") }
}

/// slice_type from the start of a slice header (after the NAL header byte).
fn slice_type(header: &[u8]) -> Option<u32> {
    let data = unescape(&header[..header.len().min(16)]);
    let mut r = Bits { data: &data, pos: 0 };
    r.ue()?; // first_mb_in_slice
    r.ue()
}

fn has_recovery_point(sei: &[u8]) -> bool {
    let mut i = 0;
    while i < sei.len() && sei[i] != 0x80 {
        let mut kind = 0usize;
        while i < sei.len() && sei[i] == 0xff {
            kind += 255;
            i += 1;
        }
        let Some(&b) = sei.get(i) else { return false };
        kind += b as usize;
        i += 1;
        let mut size = 0usize;
        while i < sei.len() && sei[i] == 0xff {
            size += 255;
            i += 1;
        }
        let Some(&b) = sei.get(i) else { return false };
        size += b as usize;
        i += 1;
        if kind == 6 {
            return true;
        }
        i += size;
    }
    false
}

pub(crate) fn nal_units(buf: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= buf.len() {
        if buf[i] == 0 && buf[i + 1] == 0 && buf[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::with_capacity(starts.len());
    for (k, &s) in starts.iter().enumerate() {
        let mut e = starts.get(k + 1).map(|n| n - 3).unwrap_or(buf.len());
        while e > s && buf[e - 1] == 0 {
            e -= 1;
        }
        out.push(&buf[s..e]);
    }
    out.into_iter()
}

fn unescape(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut zeros = 0;
    for &b in data {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
}

impl Bits<'_> {
    fn bit(&mut self) -> Option<u32> {
        let byte = *self.data.get(self.pos / 8)?;
        let v = (byte >> (7 - self.pos % 8)) & 1;
        self.pos += 1;
        Some(v as u32)
    }
    fn bits(&mut self, n: u32) -> Option<u32> {
        let mut v = 0;
        for _ in 0..n {
            v = (v << 1) | self.bit()?;
        }
        Some(v)
    }
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some((1u32 << zeros) - 1 + self.bits(zeros)?)
    }
    fn se(&mut self) -> Option<i32> {
        let v = self.ue()?;
        Some(if v % 2 == 1 { v.div_ceil(2) as i32 } else { -((v / 2) as i32) })
    }
}

fn skip_scaling_list(r: &mut Bits, size: usize) -> Option<()> {
    let (mut last, mut next) = (8i32, 8i32);
    for _ in 0..size {
        if next != 0 {
            next = (last + r.se()? + 256) % 256;
        }
        if next != 0 {
            last = next;
        }
    }
    Some(())
}

fn parse_sps(d: &[u8]) -> Option<(u32, u32)> {
    let mut r = Bits { data: d, pos: 0 };
    let profile = r.bits(8)?;
    r.bits(16)?; // constraint flags + level
    r.ue()?; // sps id
    let mut chroma_format = 1;
    if matches!(profile, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135) {
        chroma_format = r.ue()?;
        if chroma_format == 3 {
            r.bit()?;
        }
        r.ue()?;
        r.ue()?;
        r.bit()?;
        if r.bit()? == 1 {
            let lists = if chroma_format != 3 { 8 } else { 12 };
            for i in 0..lists {
                if r.bit()? == 1 {
                    skip_scaling_list(&mut r, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    r.ue()?; // log2_max_frame_num
    match r.ue()? {
        0 => {
            r.ue()?;
        }
        1 => {
            r.bit()?;
            r.se()?;
            r.se()?;
            for _ in 0..r.ue()? {
                r.se()?;
            }
        }
        _ => {}
    }
    r.ue()?; // max_num_ref_frames
    r.bit()?;
    let w_mbs = r.ue()? + 1;
    let h_map = r.ue()? + 1;
    let frame_mbs_only = r.bit()?;
    if frame_mbs_only == 0 {
        r.bit()?;
    }
    r.bit()?;
    let mut w = w_mbs * 16;
    let mut h = (2 - frame_mbs_only) * h_map * 16;
    if r.bit()? == 1 {
        let (cl, cr, ct, cb) = (r.ue()?, r.ue()?, r.ue()?, r.ue()?);
        let (sx, sy) = match chroma_format {
            0 => (1, 2 - frame_mbs_only),
            1 => (2, 2 * (2 - frame_mbs_only)),
            2 => (2, 2 - frame_mbs_only),
            _ => (1, 2 - frame_mbs_only),
        };
        w = w.saturating_sub((cl + cr) * sx);
        h = h.saturating_sub((ct + cb) * sy);
    }
    Some((w, h))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Real 1920x1080 SPS + PPS headers produced by ffmpeg (libx264 and NVENC).
    const X264_1080: &[u8] = &[
        0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x28, 0xac, 0xd9, 0x40, 0x78, 0x02, 0x27, 0xe5, 0xc0,
        0x44, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00, 0x00, 0x03, 0x00, 0xc8, 0x3c, 0x60, 0xc6, 0x58, 0x00,
        0x00, 0x00, 0x01, 0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0,
    ];
    const NVENC_1080: &[u8] = &[
        0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x28, 0xac, 0x2c, 0xa5, 0x01, 0xe0, 0x08, 0x9f, 0x97,
        0x01, 0x10, 0x00, 0x00, 0x3e, 0x80, 0x00, 0x0c, 0x35, 0x0e, 0x00, 0x00, 0x03, 0x01, 0x6e, 0x36,
        0x00, 0x00, 0x7a, 0x12, 0x0b, 0xbc, 0xa2, 0x3e, 0x38, 0x53, 0x2c, 0x00, 0x00, 0x00, 0x01, 0x68,
    ];

    #[test]
    fn reads_1080p_from_x264() {
        assert_eq!(sps_resolution(X264_1080), Some((1920, 1080)));
    }

    #[test]
    fn reads_1080p_from_nvenc() {
        assert_eq!(sps_resolution(NVENC_1080), Some((1920, 1080)));
    }

    #[test]
    fn keyframes_include_i_slices_and_recovery_points() {
        // IDR
        assert!(is_keyframe(&[0, 0, 0, 1, 0x65, 0x88]));
        // non-IDR slice, first_mb=0 (1), slice_type=7 (I) -> ue 7 = 0001000
        assert!(is_keyframe(&[0, 0, 0, 1, 0x21, 0b1000_1000, 0x00]));
        // non-IDR slice, first_mb=0, slice_type=5 (P) -> ue 5 = 00110
        assert!(!is_keyframe(&[0, 0, 0, 1, 0x41, 0b1001_1000]));
        // SEI with a recovery point (payload type 6, size 1)
        assert!(is_keyframe(&[0, 0, 0, 1, 0x06, 0x06, 0x01, 0x84, 0x80]));
        // SEI with something else only (type 5, user data)
        assert!(!is_keyframe(&[0, 0, 0, 1, 0x06, 0x05, 0x01, 0x00, 0x80]));
        assert_eq!(describe(&[0, 0, 0, 1, 0x21, 0b1000_1000, 0x00]), "I-slice");
    }

    #[test]
    fn param_sets_are_extracted() {
        let mut buf = X264_1080.to_vec();
        buf.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88]);
        let ps = param_sets(&buf).unwrap();
        assert!(has_sps(&ps));
        assert!(!has_idr(&ps));
        assert_eq!(param_sets(&[0, 0, 0, 1, 0x41, 0x9a]), None);
    }

    #[test]
    fn finds_idr() {
        assert!(has_idr(&[0, 0, 0, 1, 0x65, 0x88]));
        assert!(!has_idr(&[0, 0, 0, 1, 0x41, 0x9a]));
    }
}
