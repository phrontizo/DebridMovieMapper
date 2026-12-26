use super::super::tests::{ebml_elem, ebml_elem_unknown_size};
use super::super::{parse_mkv_tracks, Track};
use super::*;
use crate::points::Sound;

fn bytes(hex: &str) -> Vec<u8> {
    let digits = hex.as_bytes().chunks(2);
    let byte = |two: &[u8]| u8::from_str_radix(std::str::from_utf8(two).unwrap(), 16).unwrap();
    digits.map(byte).collect()
}

/// The frame of `size` bytes with the header `header`, in hexadecimal digits.
fn frame(header: &str, size: usize) -> Vec<u8> {
    let mut frame = bytes(header);
    frame.resize(size, 0);
    frame
}

/// The starts of frames that streaming services and discs have, as ffprobe reads them too.
/// 5.1 with Atmos.
fn atmos() -> Vec<u8> {
    frame(
        "0b7704ff3f863ffa49008c20808800d00d735ef81ae6bdef0200c30c",
        2560,
    )
}
/// 5.1 without it.
fn plain() -> Vec<u8> {
    frame(
        "0b7704ff3f86bffa49008d00340000000200000004708030c30c30ff",
        2560,
    )
}
/// Stereo.
fn stereo() -> Vec<u8> {
    frame(
        "0b7701bf3487ffe00620000000460800bc040401010063e7cf9f3e7c",
        896,
    )
}
/// The DD that comes before a DD+ frame of further channels.
fn dd() -> Vec<u8> {
    frame("0b77f1242230e1cffce269c00003e955e1861861ff3abe7c", 2304)
}
/// The further channels, with Atmos.
fn further() -> Vec<u8> {
    frame(
        "0b77447f3a867ffa01020808800d00000011c200c30c30ff9d5f3e7c",
        2304,
    )
}

#[test]
fn a_frame_says_its_size_and_whether_it_is_atmos() {
    for (frame, atmos) in [
        (atmos(), Some(true)),
        (plain(), Some(false)),
        (stereo(), Some(false)),
        (dd(), None),
        (further(), Some(true)),
    ] {
        assert_eq!(read_frame(&frame), Some((frame.len(), atmos)));
        // Cut within the header it says nothing, and never the wrong thing.
        for end in 0..28.min(frame.len()) {
            let of_the_cut = read_frame(&frame[..end]);
            assert!(of_the_cut.is_none_or(|(_, said)| said == atmos), "{end}");
        }
    }
    // The bytes of DD per sample rate, by the size its header gives.
    for (code, size) in [
        (0x00, Some(128)),
        (0x22, Some(2304)),
        (0x23, Some(2304)),
        (0x24, Some(2560)),
        (0x5C, Some(1670)),
        (0x5D, Some(1672)),
        (0xA4, Some(3840)),
        (0x26, None),
        (0xC0, None),
    ] {
        assert_eq!(dd_frame_size(code), size, "{code:#x}");
    }
}

/// Writes fields of bits one after another.
#[derive(Default)]
struct Fields(Vec<bool>);

impl Fields {
    fn put(mut self, value: u32, count: u32) -> Self {
        self.0
            .extend((0..count).rev().map(|bit| value >> bit & 1 == 1));
        self
    }

    fn bytes(self) -> Vec<u8> {
        let of_a_byte = |bits: &[bool]| {
            let value = bits.iter().fold(0, |sum, bit| sum << 1 | u8::from(*bit));
            value << (8 - bits.len())
        };
        self.0.chunks(8).map(of_a_byte).collect()
    }
}

/// The start of a frame: its kind, its sample rate, its count of blocks, its mode and whether it has
/// a channel for low sounds.
fn start(kind: u32, rate: u32, blocks: u32, mode: u32, low: u32) -> Fields {
    let sized = Fields::default().put(0x0B77, 16).put(kind, 2).put(0, 3);
    let sized = sized.put(499, 11).put(rate, 2).put(blocks, 2);
    sized.put(mode, 3).put(low, 1).put(16, 5)
}

/// Each optional field moves the flag, so a frame that has them is read to the bit.
#[test]
fn the_flag_is_found_behind_every_optional_field() {
    let with_all_of_two_programmes = start(0, 0, 0, 0, 0)
        .put(0x3F_FF, 14) // the volumes of the first
        .put(0x3F_FF, 14) // and of the second
        .put(1, 1) // how to mix it down
        .put(0x7F, 7)
        .put(0x7F, 7)
        .put(0x7F, 7)
        .put(1, 2)
        .put(0x1F, 5)
        .put(0x7F_FF, 15)
        .put(0x7F_FF, 15)
        .put(1, 1)
        .put(0x1F, 5) // the one block
        .put(1, 1) // what it is meant for
        .put(0x1F, 5)
        .put(0x1FF, 9)
        .put(0x1FF, 9)
        .put(1, 1)
        .put(1, 1); // the one that says where a converter starts
    let of_5_1 = start(0, 0, 3, 7, 1)
        .put(0, 6)
        .put(1, 1)
        .put(0x3F_FF, 14) // the levels of the channels
        .put(0x3F, 6) // of the low one
        .put(0x7F, 7)
        .put(0x7F, 7)
        .put(3, 2)
        .put(1, 5) // three bytes
        .put(0xFF_FFFF, 24)
        .put(1, 1)
        .put(0x3F, 6) // the first of six blocks
        .put(0, 5)
        .put(1, 1)
        .put(0x1F, 5)
        .put(3, 2)
        .put(0x1FF, 9)
        .put(1, 1);
    let mix_of_twelve_bits = start(0, 0, 1, 2, 0)
        .put(0, 6)
        .put(1, 1)
        .put(0, 1)
        .put(0, 1)
        .put(2, 2)
        .put(0xFFF, 12)
        .put(1, 1)
        .put(0x3F, 6)
        .put(0x3F, 6)
        .put(1, 1)
        .put(0x1F, 5)
        .put(0xF, 4)
        .put(0, 1)
        .put(1, 1)
        .put(1, 1);
    let further_channels = start(1, 0, 3, 5, 0)
        .put(0, 6)
        .put(0x1_FFFF, 17)
        .put(1, 1)
        .put(0x3F_FF, 14)
        .put(0, 1);
    let converted = start(2, 0, 2, 2, 0).put(0, 6).put(0, 2).put(0x7F, 7);
    let converted_of_six_blocks = start(2, 0, 3, 2, 0).put(0, 6).put(0, 2).put(0x3F, 6);
    let at_half_the_rate = start(0, 3, 1, 2, 0)
        .put(0, 6)
        .put(0, 1)
        .put(1, 1)
        .put(0x1F, 5)
        .put(0xF, 4)
        .put(0, 1);
    for (case, header) in [
        ("two programmes", with_all_of_two_programmes),
        ("5.1", of_5_1),
        ("twelve bits", mix_of_twelve_bits),
        ("further channels", further_channels),
        ("converted", converted),
        ("converted, six blocks", converted_of_six_blocks),
        ("half the rate", at_half_the_rate),
    ] {
        // None of the additional information, one byte of it without the flag, and two with it.
        for (last, atmos) in [
            (Fields::default().put(0, 1), false),
            (Fields::default().put(1, 1).put(0, 6).put(0xFE, 8), false),
            (Fields::default().put(1, 1).put(1, 6).put(0x01, 8), true),
        ] {
            let mut bits = header.0.clone();
            bits.extend(last.0);
            // What comes after the header is all set, so a flag looked for too late is found.
            bits.extend([!atmos; 64]);
            let said = read_frame(&Fields(bits).bytes());
            assert_eq!(said, Some((1000, Some(atmos))), "{case}");
        }
    }
}

/// What the format keeps for later is no answer.
#[test]
fn a_reserved_header_says_nothing() {
    let rest = |fields: Fields| fields.put(0, 26).put(0, 20).bytes();
    assert!(read_frame(&rest(start(0, 0, 3, 2, 0))).is_some());
    assert!(read_frame(&rest(start(0, 3, 2, 2, 0))).is_some());
    assert_eq!(read_frame(&rest(start(3, 0, 3, 2, 0))), None);
    assert_eq!(read_frame(&rest(start(0, 3, 3, 2, 0))), None);
}

/// How the sizes of the frames of a block are given.
#[derive(Clone, Copy, Debug)]
enum Lacing {
    None,
    Xiph,
    Ebml,
    Fixed,
}

/// The content of a block of the track `number` with `frames`.
fn block(number: u8, lacing: Lacing, frames: &[Vec<u8>]) -> Vec<u8> {
    let sizes = frames[..frames.len() - 1].iter().map(Vec::len);
    let of_the_sizes: Vec<u8> = match lacing {
        Lacing::None | Lacing::Fixed => vec![],
        Lacing::Xiph => sizes
            .flat_map(|size| {
                let mut said = vec![0xFF; size / 255];
                said.push((size % 255) as u8);
                said
            })
            .collect(),
        Lacing::Ebml => sizes
            .flat_map(|size| [0x40 | (size >> 8) as u8, size as u8])
            .collect(),
    };
    let flags = match lacing {
        Lacing::None => 0x80,
        Lacing::Xiph => 0x82,
        Lacing::Fixed => 0x84,
        Lacing::Ebml => 0x86,
    };
    let mut block = vec![0x80 | number, 0, 0, flags];
    if !matches!(lacing, Lacing::None) {
        block.push(frames.len() as u8 - 1);
    }
    block.extend(of_the_sizes);
    block.extend(frames.concat());
    block
}

/// The TrackEntry of a sound track with the number `number`, with `more` of its elements.
fn sound(number: u8, codec: &str, more: &[u8]) -> Vec<u8> {
    let mut entry = ebml_elem(0xD7, &[number]);
    entry.extend(ebml_elem(0x83, &[2]));
    entry.extend(ebml_elem(0x86, codec.as_bytes()));
    entry.extend_from_slice(more);
    ebml_elem(0xAE, &entry)
}

/// A whole MKV with the TrackEntries `tracks`, and `after` them.
fn mkv(tracks: &[Vec<u8>], after: &[u8]) -> Vec<u8> {
    let mut content = ebml_elem(0x1654AE6B, &tracks.concat());
    content.extend_from_slice(after);
    let mut file = ebml_elem(0x1A45DFA3, &[]);
    file.extend(ebml_elem(0x18538067, &content));
    file
}

fn cluster(blocks: &[Vec<u8>]) -> Vec<u8> {
    let mut content = ebml_elem(0xE7, &[0]);
    content.extend(blocks.concat());
    ebml_elem(0x1F43B675, &content)
}

/// The format of each track of `file`, and whether the sound says that it is no Atmos.
fn read(file: &[u8]) -> Vec<(Option<Sound>, bool)> {
    let probed = parse_mkv_tracks(file).expect("parse");
    let said = |t: &Track| (t.format, t.plain_dd_plus);
    probed.tracks.iter().map(said).collect()
}

const ATMOS: (Option<Sound>, bool) = (Some(Sound::DdPlusAtmos), false);
const PLAIN: (Option<Sound>, bool) = (Some(Sound::DdPlus), true);
const NOT_SAID: (Option<Sound>, bool) = (Some(Sound::DdPlus), false);

#[test]
fn an_mkv_says_whether_its_dd_plus_is_atmos() {
    let simple =
        |number, lacing, frames: &[Vec<u8>]| ebml_elem(0xA3, &block(number, lacing, frames));
    for lacing in [Lacing::Xiph, Lacing::Ebml, Lacing::Fixed] {
        for (frames, expected) in [
            (vec![atmos(); 8], ATMOS),
            (vec![plain(); 8], PLAIN),
            (vec![[dd(), further()].concat(); 4], ATMOS),
            (vec![dd(); 4], NOT_SAID),
            (vec![vec![0; 500]; 2], NOT_SAID),
        ] {
            let file = mkv(
                &[sound(2, "A_EAC3", &[])],
                &cluster(&[simple(2, lacing, &frames)]),
            );
            assert_eq!(read(&file), [expected], "{lacing:?}");
        }
    }

    // Each track by its own number, in a Block of a group as well, and one of another format by its
    // name alone.
    let tracks = [
        sound(1, "A_EAC3", &[]),
        sound(2, "A_AC3", &[]),
        sound(3, "A_EAC3", &[]),
        sound(4, "A_EAC3", &[]),
        sound(5, "A_EAC3", &[]),
    ];
    let of_four = ebml_elem(0xA1, &block(4, Lacing::None, &[atmos()]));
    let blocks = [
        simple(9, Lacing::None, &[vec![1; 300]]),
        simple(3, Lacing::None, &[plain()]),
        simple(3, Lacing::None, &[atmos()]),
        simple(2, Lacing::None, &[dd()]),
        ebml_elem(0xA0, &of_four),
        simple(1, Lacing::None, &[atmos()]),
    ];
    let dd = (Some(Sound::Dd), false);
    let expected = [ATMOS, dd, PLAIN, ATMOS, NOT_SAID];
    assert_eq!(read(&mkv(&tracks, &cluster(&blocks))), expected);

    // Over several clusters, with no size given and with other elements before them.
    let mut after = ebml_elem(0x1254C367, &[0; 600]);
    for one in &blocks {
        after.extend(ebml_elem_unknown_size(0x1F43B675, one));
    }
    assert_eq!(read(&mkv(&tracks, &after)), expected);
}

/// A part of a file that ends before the sound, within a block of it or in an element before it
/// leaves the tracks as they are.
#[test]
fn a_file_cut_before_its_sound_says_nothing_of_atmos() {
    let first = ebml_elem(0xA3, &block(1, Lacing::None, &[atmos()]));
    let file = mkv(&[sound(1, "A_EAC3", &[])], &cluster(&[first]));
    let to_the_sound = file.len() - 2560;
    for end in to_the_sound - 12..file.len() {
        assert_eq!(read(&file[..end]), [NOT_SAID], "{end}");
    }
    assert_eq!(read(&file), [ATMOS]);
}

/// The `ContentEncodings` of a track with `encodings`, each its compression.
fn encodings(encodings: &[&[u8]]) -> Vec<u8> {
    let each = encodings.iter();
    let each = each.flat_map(|one| ebml_elem(0x6240, &ebml_elem(0x5034, one)));
    ebml_elem(0x6D80, &each.collect::<Vec<u8>>())
}

/// A file can leave out the bytes all frames of a track start with, and say them once.
#[test]
fn a_start_that_is_left_out_is_put_back() {
    let stripped = [ebml_elem(0x4254, &[3]), ebml_elem(0x4255, &SYNC)].concat();
    let packed = ebml_elem(0x4254, &[0]);
    let encrypted = ebml_elem(0x6D80, &ebml_elem(0x6240, &ebml_elem(0x5033, &[1])));
    let bare = |whole: Vec<u8>| whole[2..].to_vec();
    for (more, frames, expected) in [
        (encodings(&[&stripped]), vec![bare(atmos()); 2], ATMOS),
        (encodings(&[&stripped]), vec![bare(plain()); 2], PLAIN),
        (
            encodings(&[&stripped]),
            vec![[bare(dd()), further()].concat(); 2],
            ATMOS,
        ),
        (encodings(&[&packed]), vec![atmos(); 2], NOT_SAID),
        (encodings(&[&stripped, &packed]), vec![atmos(); 2], NOT_SAID),
        (encrypted, vec![atmos(); 2], NOT_SAID),
    ] {
        let first = ebml_elem(0xA3, &block(1, Lacing::Fixed, &frames));
        let file = mkv(&[sound(1, "A_EAC3", &more)], &cluster(&[first]));
        assert_eq!(read(&file), [expected]);
    }
}

/// Whatever a byte is changed to, and wherever the file is cut, the tracks are read or refused.
#[test]
fn no_changed_byte_stops_the_read() {
    let frames = [[dd(), further()].concat(), [dd(), further()].concat()];
    let first = ebml_elem(0xA3, &block(1, Lacing::Xiph, &frames));
    let file = mkv(&[sound(1, "A_EAC3", &[])], &cluster(&[first]));
    let starts_at = file.windows(2).position(|two| two == SYNC).unwrap();
    let heads = (0..starts_at + 8).chain(starts_at + 2304..starts_at + 2340);
    for at in heads {
        for value in [0, 1, 0x7F, 0x80, 0xFF] {
            let mut changed = file.clone();
            changed[at] = value;
            let _ = parse_mkv_tracks(&changed);
        }
    }
}
