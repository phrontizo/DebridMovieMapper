use super::super::tests::ebml_elem;
use super::super::{parse_mkv_tracks, parse_mp4_tracks, Picture, Video};
use super::*;

fn bytes(hex: &str) -> Vec<u8> {
    let digits = hex.as_bytes().chunks(2);
    let byte = |two: &[u8]| u8::from_str_radix(std::str::from_utf8(two).unwrap(), 16).unwrap();
    digits.map(byte).collect()
}

/// A decoder configuration record with `units`, each of its type.
fn record(units: &[(u8, &[u8])]) -> Vec<u8> {
    let mut record = vec![1; 22];
    record.push(units.len() as u8);
    for (kind, unit) in units {
        record.extend([0x80 | kind, 0, 1]);
        record.extend((unit.len() as u16).to_be_bytes());
        record.extend_from_slice(unit);
    }
    record
}

const PQ: Transfer = Transfer::Of(16);
const BT709: Transfer = Transfer::Of(1);

/// The parameter sets of films and episodes as streaming services and encoders write them, with
/// what ffprobe reads from each.
const REAL: [(&str, Transfer); 10] = [
    // HDR10 of which the container said nothing.
    ("42010122200000030090000003000003007ba003c08010e4d96666924c2e6a1220056c2000007d20000bb801", PQ),
    ("420101222000000300900000030000030099a003c0801107cad965d29084645ff8c06d4244026d8400000fa40001770020", PQ),
    // The base of Dolby Vision, with guards among the numbers of its timing.
    ("420101022000000300900000030000030096a001e020021c4d9e62e490a4404ee10ac2262797dfe8f3672fe8e65325efe8e6ccbf461421388ac4997bfa39b32fd1851139ab126fd997e8c29a7256537e8c292b016a1220136c2000007d20000bb81f4ddef7e00bd0017a8017a002f510", PQ),
    // An encoder of a graphics card, with a pixel shape given as two numbers.
    ("420101022000000300900000030000030078a003c08010e4d9e479242900ce4aca6fd18525602d4244026d8400000300040000030063e8abdefc016b002d7002d6005ae2000000084401c172f692fc90", PQ),
    ("420101022000000300900000030000030078a003c08010e4d96562a4930a9a80808082000007d20000bb8010", BT709),
    ("42010122200000030090000003000003007ba002d08010e4d96566924caf016a02020208000003000800000300c040", BT709),
    ("420101014000000300900000030000030078a003c080341f1f96674a421191bff0c05a8080808200000300020000030030c00bbca20000895440000b71b020", BT709),
    ("420101022000000300900000030000030078a003c08010e4d96562a4930a80400000fa4000177002", Transfer::NotStated),
    ("42010101600000030090000003000003005da00280802d165998a9246daf016808000003000800000300c840", Transfer::NotStated),
    // Lists of its own for the scaling.
    ("420101222000000300900000030000030078a003c08010e4d96562a4932020916ab9bd75164aaa8895495112aaa88b527116af9bdf5112bae22dd54daaee6f55716aaaa6b5c9fa92552922c9552444aa5a8b2555cdebe24955116be22dd736aba9bd554de4ea2cd555113a92e2c9775112b96a6ff516eaaa225527165aaa889d495164aae22577c45bba9b57dcdeeae2ffc44aaea2c9d545eaaa6ffc44baa88972549795444e4ae22525544592ae6dd724daaa926f572444ea5b8b255d445bbe22772dc44aa6a8b35dd4dabea6f755700800001f480002ee0040", Transfer::NotStated),
];

#[test]
fn a_stream_states_its_transfer_characteristics() {
    for (set, says) in REAL {
        let set = bytes(set);
        // The set of the video's own parameters, which comes first, is passed over.
        let config = record(&[(32, &[0x40, 1, 12, 1]), (33, &set), (34, &[0x44, 1])]);
        assert_eq!(transfer(&config), Some(says), "{set:x?}");
        // Cut anywhere, and with any byte changed, it is read or not, and nothing more happens.
        for end in 0..config.len() {
            let _ = transfer(&config[..end]);
        }
        for at in 0..config.len() {
            for value in [0, 1, 0x7F, 0xFF] {
                let mut changed = config.clone();
                changed[at] = value;
                let _ = transfer(&changed);
            }
        }
    }
    // One that holds no set of the stream's parameters says nothing.
    assert_eq!(transfer(&record(&[])), None);
    assert_eq!(transfer(&record(&[(32, &[0x40, 1, 12, 1])])), None);
    assert_eq!(transfer(&[]), None);
}

/// Writes fields of bits one after another.
#[derive(Clone, Default)]
struct Fields(Vec<bool>);

impl Fields {
    fn put(mut self, value: u64, count: u32) -> Self {
        self.0
            .extend((0..count).rev().map(|bit| value >> bit & 1 == 1));
        self
    }

    /// Numbers of a size of their own (Exp-Golomb).
    fn numbers(mut self, values: &[u64]) -> Self {
        for value in values {
            let size = (value + 1).ilog2();
            self = self.put(0, size).put(value + 1, size + 1);
        }
        self
    }

    /// `more` after these.
    fn then(mut self, more: Fields) -> Self {
        self.0.extend(more.0);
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

/// Every part of the set that can be there or not moves what comes after it, so one that has each of
/// them is read to the bit. Ones stand for the values, which would be misread as longer numbers.
#[test]
fn the_transfer_is_found_behind_every_optional_part() {
    let fields = Fields::default;
    let plain_head = fields().put(0, 4).put(0, 3).put(1, 1).put(u64::MAX, 64);
    let plain_head = plain_head.put(u64::MAX, 32).numbers(&[0, 1]);
    // Two further layers, the first with its profile and its level and the second with its level.
    let layered_head = fields().put(0, 4).put(2, 3).put(1, 1);
    let layered_head = layered_head.put(u64::MAX, 64).put(u64::MAX, 32);
    let layered_head = layered_head.put(0b11_01, 4).put(0, 12);
    let layered_head = layered_head.put(u64::MAX, 64).put(u64::MAX, 32);
    // With all three of its colours whole, and each on its own.
    let layered_head = layered_head.put(u64::MAX, 8).numbers(&[0, 3]).put(1, 1);

    let size = fields().numbers(&[1920, 1080]);
    let whole = size.clone().put(0, 1).numbers(&[2, 2, 4]);
    let cropped = size.put(1, 1).numbers(&[0, 0, 0, 4, 2, 2, 12]);
    let of_the_last_layer = fields().put(0, 1).numbers(&[4, 2, 5]);
    let of_three_layers = fields().put(1, 1).numbers(&[1, 0, 0, 2, 1, 0, 4, 2, 5]);
    let blocks = fields().numbers(&[0, 3, 0, 3, 1, 1]);

    let no_lists = fields().put(0, 1);
    let usual_lists = fields().put(1, 1).put(0, 1);
    let mut own_lists = fields().put(1, 1).put(1, 1);
    for (of_the_size, count) in [(6, 16), (6, 64), (6, 65), (2, 65)] {
        for nth in 0..of_the_size {
            own_lists = match nth {
                0 => own_lists.put(0, 1).numbers(&[0]),
                _ => own_lists.put(1, 1).numbers(&vec![3; count]),
            };
        }
    }
    let no_raw_blocks = fields().put(0b11, 2).put(0, 1);
    let raw_blocks = fields().put(0b11, 2).put(1, 1).put(0xFF, 8);
    let raw_blocks = raw_blocks.numbers(&[0, 2]).put(1, 1);

    let no_sets = fields().numbers(&[0]);
    // The first has two pictures before and one after it. The second is the first with one picture
    // left out, so it has three of the four, and the third takes over all of those and one more.
    let sets = fields()
        .numbers(&[3, 2, 1, 0])
        .put(1, 1)
        .numbers(&[1])
        .put(1, 1);
    let sets = sets.numbers(&[0]).put(1, 1);
    let sets = sets.put(1, 1).put(1, 1).numbers(&[0]).put(0b10_0011, 6);
    let sets = sets.put(1, 1).put(0, 1).numbers(&[2]).put(0b1111, 4);
    let no_far_ones = fields().put(0, 1);
    let far_ones = fields().put(1, 1).numbers(&[2]);
    let far_ones = far_ones.put(0x1_FFFF, 17).put(0x1_FFFF, 17);

    for (case, set) in [
        (
            "plain",
            plain_head
                .clone()
                .then(whole)
                .then(of_the_last_layer.clone())
                .then(blocks.clone())
                .then(no_lists)
                .then(no_raw_blocks.clone())
                .then(no_sets)
                .then(no_far_ones.clone()),
        ),
        (
            "layers",
            layered_head
                .then(cropped.clone())
                .then(of_three_layers)
                .then(blocks.clone())
                .then(usual_lists)
                .then(no_raw_blocks)
                .then(sets.clone())
                .then(far_ones),
        ),
        (
            "lists",
            plain_head
                .then(cropped)
                .then(of_the_last_layer)
                .then(blocks)
                .then(own_lists)
                .then(raw_blocks)
                .then(sets)
                .then(no_far_ones),
        ),
    ] {
        let set = set.put(0b11, 2);
        let shape = fields().put(1, 1).put(255, 8).put(0x0004_0003, 32);
        let known_shape = fields().put(1, 1).put(1, 8);
        let scan = fields().put(0b11, 2);
        for (usage, says) in [
            (fields().put(0, 1), Transfer::NotStated),
            (fields().put(1, 1).put(0, 3), Transfer::NotStated),
            (
                fields()
                    .put(1, 1)
                    .then(shape.clone())
                    .then(scan.clone())
                    .put(1, 1)
                    .put(0b1010, 4)
                    .put(0, 1),
                Transfer::NotStated,
            ),
            (
                fields()
                    .put(1, 1)
                    .then(shape)
                    .then(scan)
                    .put(1, 1)
                    .put(0b1010, 4)
                    .put(1, 1)
                    .put(9, 8)
                    .put(16, 8),
                PQ,
            ),
            (
                fields()
                    .put(1, 1)
                    .then(known_shape)
                    .put(0, 1)
                    .put(1, 1)
                    .put(0b1011, 4)
                    .put(1, 1)
                    .put(9, 8)
                    .put(18, 8),
                Transfer::Of(18),
            ),
            (
                fields()
                    .put(1, 1)
                    .put(0, 1)
                    .put(0, 1)
                    .put(1, 1)
                    .put(0b1010, 4)
                    .put(1, 1)
                    .put(2, 8)
                    .put(2, 8),
                Transfer::NotStated,
            ),
        ] {
            // What follows are ones, which no field that is looked for has.
            let whole = set.clone().then(usage).put(u64::MAX, 40).bytes();
            assert_eq!(of_the_parameters(&whole), Some(says), "{case}");
        }
    }
}

/// An MKV and an MP4 with a video track of 1920 by 1080, `codec` and `config`, and what their
/// containers say of the colour and of Dolby Vision.
fn both(hevc: bool, config: &[u8], transfer: Option<u8>, vision: Option<u8>) -> [Video; 2] {
    let mut image = ebml_elem(0xB0, &1920u16.to_be_bytes());
    image.extend(ebml_elem(0xBA, &1080u16.to_be_bytes()));
    if let Some(transfer) = transfer {
        image.extend(ebml_elem(0x55B0, &ebml_elem(0x55BA, &[transfer])));
    }
    let id: &[u8] = if hevc {
        b"V_MPEGH/ISO/HEVC"
    } else {
        b"V_MPEG4/ISO/AVC"
    };
    let mut entry = [ebml_elem(0x83, &[1]), ebml_elem(0x86, id)].concat();
    entry.extend(ebml_elem(0x63A2, config));
    entry.extend(ebml_elem(0xE0, &image));
    let record = vision.map(|other| [1, 0, 0, 0, other << 4]);
    if let Some(record) = &record {
        let mapping = [ebml_elem(0x41E7, b"dvcC"), ebml_elem(0x41ED, record)].concat();
        entry.extend(ebml_elem(0x41E4, &mapping));
    }
    let tracks = ebml_elem(0x1654AE6B, &ebml_elem(0xAE, &entry));
    let mkv = [ebml_elem(0x1A45DFA3, &[]), ebml_elem(0x18538067, &tracks)].concat();

    let mp4_box = |kind: &[u8; 4], payload: &[u8]| {
        let size = payload.len() as u32 + 8;
        [&size.to_be_bytes()[..], kind, payload].concat()
    };
    let mut sample = vec![0; 78];
    sample[24..28].copy_from_slice(&[7, 0x80, 4, 0x38]);
    sample.extend(mp4_box(if hevc { b"hvcC" } else { b"avcC" }, config));
    if let Some(transfer) = transfer {
        let colour = [&b"nclx"[..], &[0, 9, 0, transfer, 0, 9, 0]].concat();
        sample.extend(mp4_box(b"colr", &colour));
    }
    if let Some(record) = &record {
        sample.extend(mp4_box(b"dvcC", record));
    }
    let entry = mp4_box(if hevc { b"hvc1" } else { b"avc1" }, &sample);
    let table = mp4_box(b"stsd", &[&[0, 0, 0, 0, 0, 0, 0, 1], &entry[..]].concat());
    let handler = [&[0; 8], &b"vide"[..], &[0; 13]].concat();
    let table = mp4_box(b"minf", &mp4_box(b"stbl", &table));
    let media = [mp4_box(b"hdlr", &handler), table].concat();
    let track = mp4_box(b"trak", &mp4_box(b"mdia", &media));
    let head = mp4_box(b"ftyp", b"isom\0\0\0\0isom");
    let mp4 = [head, mp4_box(b"moov", &track)].concat();
    [
        parse_mkv_tracks(&mkv).expect("an MKV").video,
        parse_mp4_tracks(&mp4).expect("an MP4").video,
    ]
}

/// The stream is asked only where the container states no picture, and only that of HEVC.
#[test]
fn a_file_has_the_picture_of_its_stream_where_the_container_states_none() {
    let config = |nth: usize| record(&[(33, &bytes(REAL[nth].0))]);
    let [pq, bt709, unstated] = [config(0), config(4), config(7)];
    // The transfer of BT.2020 without HDR, which a stream in HLG gives for old players.
    let head = Fields::default().put(0, 7).put(1, 1).put(u64::MAX, 64);
    let head = head
        .put(u64::MAX, 32)
        .numbers(&[0, 1, 1920, 1080])
        .put(0, 1);
    let head = head
        .numbers(&[2, 2, 4])
        .put(1, 1)
        .numbers(&[4, 2, 5, 0, 3, 0, 3, 1, 1]);
    let head = head
        .put(0b0110, 4)
        .numbers(&[0])
        .put(0b0111, 4)
        .put(0b0011_0101, 8);
    let head = head.put(9, 8).put(14, 8).put(9, 8);
    let bt2020 = record(&[(33, &[&[0x42, 1], &head.bytes()[..]].concat())]);
    assert_eq!(transfer(&bt2020), Some(Transfer::Of(14)));
    let empty = record(&[]);
    let hdr10 = Some(Picture::Hdr10);
    let sdr = Some(Picture::Sdr);
    for (case, hevc, config, transfer, vision, picture, is_unstated) in [
        ("the stream's", true, &pq, None, None, hdr10, false),
        ("the stream's", true, &bt709, None, None, sdr, false),
        ("nobody's", true, &unstated, None, None, sdr, true),
        ("perhaps HLG", true, &bt2020, None, None, sdr, true),
        ("the container's", true, &pq, Some(1), None, sdr, false),
        (
            "the container's",
            true,
            &unstated,
            Some(16),
            None,
            hdr10,
            false,
        ),
        (
            "Dolby Vision",
            true,
            &unstated,
            None,
            Some(0),
            Some(Picture::DolbyVisionOnly),
            false,
        ),
        ("no parameters", true, &empty, None, None, None, false),
        ("another codec", false, &pq, None, None, None, false),
    ] {
        for video in both(hevc, config, transfer, vision) {
            assert_eq!(
                (video.picture, video.unstated),
                (picture, is_unstated),
                "{case}"
            );
            assert_eq!((video.width, video.height), (1920, 1080), "{case}");
        }
    }
}
