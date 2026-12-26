//! The transfer characteristics an HEVC stream states for itself, for a file whose container says
//! nothing of its picture. They stand in the stream's sequence parameter set (ITU-T H.265, 7.3.2.2),
//! which MKV and MP4 both hold in the track's description (ISO/IEC 14496-15, 8.3.3.1).

use super::Bits;

/// What an HEVC stream says of its transfer characteristics (ISO/IEC 23091-2).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Transfer {
    Of(u64),
    /// The stream leaves them out, or says that they are not known. A player shows it as SDR.
    NotStated,
}

/// What the first sequence parameter set in `config`, a decoder configuration record, says. `None`
/// when there is none, or it cannot be read.
pub(super) fn transfer(config: &[u8]) -> Option<Transfer> {
    let mut rest = config.get(23..)?;
    for _ in 0..config[22] {
        let (head, after) = rest.split_at_checked(3)?;
        rest = after;
        for _ in 0..u16::from_be_bytes([head[1], head[2]]) {
            let (size, after) = rest.split_at_checked(2)?;
            let size = usize::from(u16::from_be_bytes([size[0], size[1]]));
            let (unit, after) = after.split_at_checked(size)?;
            rest = after;
            // 33 is a sequence parameter set, which comes after the two bytes of its own head.
            if head[0] & 0x3F == 33 {
                return of_the_parameters(&without_the_guards(unit.get(2..)?));
            }
        }
    }
    None
}

/// `data` without the 3 that stands after each two zeros, so that no data looks like the start of
/// a unit.
fn without_the_guards(data: &[u8]) -> Vec<u8> {
    let mut bare = Vec::with_capacity(data.len());
    let mut zeros = 0;
    for &byte in data {
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        bare.push(byte);
    }
    bare
}

/// The transfer characteristics in the sequence parameter set `data`. They stand near its end, and
/// what is before them has no fixed size, so all of it is gone through.
fn of_the_parameters(data: &[u8]) -> Option<Transfer> {
    let mut bits = Bits::of(data);
    bits.skip(4)?;
    let layers = bits.take(3)? as usize;
    bits.skip(1)?;
    skip_profile(&mut bits, layers)?;
    bits.number()?;
    if bits.number()? == 3 {
        bits.skip(1)?;
    }
    bits.numbers(2)?;
    if bits.is_set()? {
        bits.numbers(4)?;
    }
    bits.numbers(2)?;
    let count_bits = bits.number()?.checked_add(4).filter(|bits| *bits <= 16)?;
    let first = if bits.is_set()? { 0 } else { layers };
    bits.numbers((layers + 1 - first) * 3)?;
    bits.numbers(6)?;
    if bits.is_set()? && bits.is_set()? {
        skip_scaling_lists(&mut bits)?;
    }
    bits.skip(2)?;
    if bits.is_set()? {
        bits.skip(8)?;
        bits.numbers(2)?;
        bits.skip(1)?;
    }
    skip_reference_sets(&mut bits)?;
    if bits.is_set()? {
        for _ in 0..bits.number()?.min(33) {
            bits.skip(count_bits as usize + 1)?;
        }
    }
    bits.skip(2)?;
    if !bits.is_set()? {
        return Some(Transfer::NotStated);
    }
    // The shape of a pixel, 255 where it is given as two numbers.
    if bits.is_set()? && bits.take(8)? == 255 {
        bits.skip(32)?;
    }
    bits.optional(1)?;
    if !bits.is_set()? {
        return Some(Transfer::NotStated);
    }
    bits.skip(4)?;
    if !bits.is_set()? {
        return Some(Transfer::NotStated);
    }
    bits.skip(8)?;
    Some(match bits.take(8)? {
        2 => Transfer::NotStated,
        stated => Transfer::Of(stated.into()),
    })
}

/// Step over the profile of the stream and those of its `layers` further layers.
fn skip_profile(bits: &mut Bits<'_>, layers: usize) -> Option<()> {
    bits.skip(96)?;
    let mut of_each = Vec::new();
    for _ in 0..layers {
        of_each.push((bits.is_set()?, bits.is_set()?));
    }
    if layers > 0 {
        bits.skip((8 - layers) * 2)?;
    }
    for (has_profile, has_level) in of_each {
        bits.skip(if has_profile { 88 } else { 0 })?;
        bits.skip(if has_level { 8 } else { 0 })?;
    }
    Some(())
}

fn skip_scaling_lists(bits: &mut Bits<'_>) -> Option<()> {
    for size in 0..4 {
        for _ in 0..if size == 3 { 2 } else { 6 } {
            if bits.is_set()? {
                let first = usize::from(size > 1);
                bits.numbers(first + (1 << (4 + size * 2)).min(64))?;
            } else {
                bits.number()?;
            }
        }
    }
    Some(())
}

/// Step over the sets of pictures a picture may refer to. One can be given by what it changes of the
/// one before it, so how many pictures each has must be counted.
fn skip_reference_sets(bits: &mut Bits<'_>) -> Option<()> {
    let sets = bits.number().filter(|sets| *sets <= 64)?;
    let mut pictures = 0;
    for nth in 0..sets {
        if nth > 0 && bits.is_set()? {
            bits.skip(1)?;
            bits.number()?;
            let mut kept = 0;
            for _ in 0..=pictures {
                let is_used = bits.is_set()?;
                kept += u32::from(is_used || bits.is_set()?);
            }
            pictures = kept;
        } else {
            let (before, after) = (bits.number()?, bits.number()?);
            pictures = before.checked_add(after).filter(|both| *both <= 32)?;
            for _ in 0..pictures {
                bits.number()?;
                bits.skip(1)?;
            }
        }
    }
    Some(())
}

#[cfg(test)]
mod tests;
