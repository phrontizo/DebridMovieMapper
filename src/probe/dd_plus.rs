//! Whether the DD+ of an MKV is Atmos. The container does not say it: the frames of the sound do,
//! in a flag of the additional information that ends their header (ETSI TS 103 420, 8.3.1). An MP4
//! repeats the flag in its `dec3` box, so this is for MKVs alone.

use super::{ebml_end, read_ebml_id, read_ebml_size};

/// A DD+ track to look for.
pub(super) struct Wanted<'a> {
    /// Its `TrackNumber`.
    pub(super) number: u64,
    /// The bytes the file leaves out at the start of each of its frames (header stripping).
    pub(super) left_out: &'a [u8],
}

/// For each of `tracks`, whether it is Atmos, by the first of its blocks that `buf` holds whole,
/// or `None` where there is none or it cannot be read. `buf` is the start of an MKV and `from` the
/// start of its Segment's content.
pub(super) fn is_atmos(buf: &[u8], from: usize, tracks: &[Wanted<'_>]) -> Vec<Option<bool>> {
    let mut found = vec![None; tracks.len()];
    let mut seen = vec![false; tracks.len()];
    let mut pos = from;
    while seen.contains(&false) {
        let head = read_ebml_id(buf, &mut pos)
            .and_then(|id| read_ebml_size(buf, &mut pos).map(|size| (id, size)));
        let Ok((id, size)) = head else {
            break;
        };
        // A Cluster and a BlockGroup are stepped into, so their sizes, which a Cluster may leave
        // out, do not matter.
        if matches!(id, 0x1F43B675 | 0xA0) {
            continue;
        }
        let Some(end) = ebml_end(pos, size).filter(|_| size != u64::MAX) else {
            break;
        };
        let Some(payload) = buf.get(pos..end) else {
            break;
        };
        // A SimpleBlock and a Block start alike.
        if matches!(id, 0xA3 | 0xA1) {
            if let Some((number, frames)) = frames_of(payload) {
                if let Some(at) = tracks.iter().position(|t| t.number == number) {
                    if !seen[at] {
                        seen[at] = true;
                        found[at] = frames_are_atmos(tracks[at].left_out, frames);
                    }
                }
            }
        }
        pos = end;
    }
    found
}

/// The number of the track the block with the payload `block` belongs to, and the bytes of its
/// frames, one after another.
fn frames_of(block: &[u8]) -> Option<(u64, &[u8])> {
    let mut pos = 0;
    let number = read_ebml_size(block, &mut pos).ok()?;
    let flags = *block.get(pos + 2)?;
    pos += 3;
    // How the sizes of several frames are given, which stand before them.
    let lacing = flags >> 1 & 3;
    if lacing != 0 {
        let sizes = *block.get(pos)?;
        pos += 1;
        for _ in 0..sizes {
            match lacing {
                1 => {
                    while *block.get(pos)? == 0xFF {
                        pos += 1;
                    }
                    pos += 1;
                }
                3 => {
                    read_ebml_size(block, &mut pos).ok()?;
                }
                // All are of one size, which is not given.
                _ => {}
            }
        }
    }
    Some((number, block.get(pos..)?))
}

/// Whether one of the `frames` has the flag for Atmos, or `None` when no DD+ frame among them can be
/// read. The first of them starts with the bytes `left_out`.
///
/// Every frame is looked at, since the sound of a moment can take several: one of plain DD for old
/// receivers, and one of DD+ after it that adds the further channels and has the flag.
fn frames_are_atmos(left_out: &[u8], frames: &[u8]) -> Option<bool> {
    let joined = [left_out, frames].concat();
    let mut rest = joined.as_slice();
    let mut answer = None;
    while rest.starts_with(&SYNC) {
        let (size, atmos) = read_frame(rest)?;
        match atmos {
            Some(true) => return atmos,
            Some(false) => answer = atmos,
            None => {}
        }
        rest = rest.get(size..).unwrap_or_default();
    }
    answer
}

/// What each frame of DD and DD+ starts with.
const SYNC: [u8; 2] = [0x0B, 0x77];

/// The size in bytes of the frame `data` starts with, and whether it is Atmos, `None` for a frame of
/// plain DD. `None` when it is neither, or is cut.
fn read_frame(data: &[u8]) -> Option<(usize, Option<bool>)> {
    // The version of the format stands at the same place in both.
    match data.get(5)? >> 3 {
        0..=10 => Some((dd_frame_size(*data.get(4)?)?, None)),
        11..=16 => {
            let size = usize::from(data[2] & 7) << 8 | usize::from(data[3]);
            Some(((size + 1) * 2, Some(has_the_flag(data)?)))
        }
        _ => None,
    }
}

/// The size in bytes of a DD frame whose fifth byte is `code`: its sample rate and its bit rate.
fn dd_frame_size(code: u8) -> Option<usize> {
    const KBITS: [usize; 19] = [
        32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 448, 512, 576, 640,
    ];
    let rate = usize::from(code & 0x3F);
    let kbits = KBITS.get(rate / 2)?;
    match code >> 6 {
        0 => Some(kbits * 4),
        // 44.1 kHz, where every other frame is a word longer.
        1 => Some((kbits * 320 / 147 + rate % 2) * 2),
        2 => Some(kbits * 6),
        _ => None,
    }
}

/// Whether the DD+ frame `data` starts with has the flag for Atmos: the last bit of the first byte
/// of its additional information. That ends the header, whose other fields are there or not by the
/// ones before them (ETSI TS 102 366, table E.1.2), so all of it is gone through. `None` when it is
/// cut.
fn has_the_flag(data: &[u8]) -> Option<bool> {
    let mut bits = Bits { data, at: 16 };
    let kind = bits.take(2)?;
    let (is_independent, is_converted) = (kind == 0, kind == 2);
    bits.take(3 + 11)?;
    let sample_rate = bits.take(2)?;
    // How many blocks of samples the frame has, 3 for six of them. A halved sample rate takes the
    // place of the count, which is six then.
    let blocks = bits.take(2)?;
    let blocks = if sample_rate == 3 { 3 } else { blocks };
    let mode = bits.take(3)?;
    let low = bits.is_set()?;
    bits.take(5)?;
    // Two channels that are two programmes have some of the fields twice.
    let programmes = if mode == 0 { 2 } else { 1 };
    for _ in 0..programmes {
        bits.take(5)?;
        bits.optional(8)?;
    }
    if kind == 1 {
        bits.optional(16)?;
    }
    // How to mix it down.
    if bits.is_set()? {
        let (has_front_centre, has_surround) = (mode > 2 && mode & 1 != 0, mode & 4 != 0);
        bits.take(if mode > 2 { 2 } else { 0 })?;
        bits.take(if has_front_centre { 6 } else { 0 })?;
        bits.take(if has_surround { 6 } else { 0 })?;
        if low {
            bits.optional(5)?;
        }
        if is_independent {
            for _ in 0..programmes {
                bits.optional(6)?;
            }
            bits.optional(6)?;
            match bits.take(2)? {
                0 => {}
                1 => bits.skip(5)?,
                2 => bits.skip(12)?,
                _ => {
                    let bytes = bits.take(5)? + 2;
                    bits.skip(bytes as usize * 8)?;
                }
            }
            if mode < 2 {
                for _ in 0..programmes {
                    bits.optional(14)?;
                }
            }
            if bits.is_set()? {
                if blocks == 0 {
                    bits.take(5)?;
                } else {
                    for _ in 0..[1, 2, 3, 6][blocks as usize] {
                        bits.optional(5)?;
                    }
                }
            }
        }
    }
    // What it is meant for.
    if bits.is_set()? {
        bits.take(3 + 1 + 1)?;
        bits.take(if mode == 2 { 4 } else { 0 })?;
        bits.take(if mode >= 6 { 2 } else { 0 })?;
        for _ in 0..programmes {
            bits.optional(8)?;
        }
        bits.take(if sample_rate < 3 { 1 } else { 0 })?;
    }
    if is_independent && blocks != 3 {
        bits.take(1)?;
    }
    if is_converted && (blocks == 3 || bits.is_set()?) {
        bits.take(6)?;
    }
    if !bits.is_set()? {
        return Some(false);
    }
    bits.take(6 + 7)?;
    bits.is_set()
}

/// Reads `data` bit by bit, the highest of each byte first.
struct Bits<'a> {
    data: &'a [u8],
    at: usize,
}

impl Bits<'_> {
    /// The next `count` bits, 32 at the most, as a number.
    fn take(&mut self, count: usize) -> Option<u32> {
        let mut value = 0;
        for at in self.at..self.at + count {
            let byte = self.data.get(at / 8)?;
            value = value << 1 | u32::from(byte >> (7 - at % 8) & 1);
        }
        self.at += count;
        Some(value)
    }

    fn is_set(&mut self) -> Option<bool> {
        Some(self.take(1)? == 1)
    }

    fn skip(&mut self, count: usize) -> Option<()> {
        self.at += count;
        (self.at <= self.data.len() * 8).then_some(())
    }

    /// Step over a field of `count` bits that is there only when the bit before it is set.
    fn optional(&mut self, count: usize) -> Option<()> {
        let count = if self.is_set()? { count } else { 0 };
        self.skip(count)
    }
}

#[cfg(test)]
mod tests;
