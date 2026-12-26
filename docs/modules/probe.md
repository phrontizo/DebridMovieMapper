# `probe.rs`

Hand-rolled MKV/MP4 track reader; `probe_tracks` fetches the first 4 MB of a CDN URL and extracts audio/subtitle language codes; `verify` checks language requirements (audio passes if any track matches any wanted language: `Lang(l)` → `[l]`, `AnyOf(v)` → `v`, `Original` → `config::original_audio_languages(original_language, spoken_languages)` — the same set acquisition ranks with; languages compare with `lang_eq` (`to_iso639_2` normalisation, which also maps TMDB's non-ISO `cn`→`yue` (Cantonese), `xx`→`zxx` (No Language) and `sh`→`hbs` (Serbo-Croatian), plus macrolanguage membership: `chi` matches `yue`/`cmn`, `hbs` matches `hrv`/`srp`/`bos`/`cnr`, `nor` matches `nob`/`nno`, members never match each other; `to_iso639_2` reads two const tables, `ISO_639_1` and `ISO_639_2_T_TO_B`, and `is_known_language_code`, which `config` uses to vet the language settings and `languages::judge` to read a sound track's tag, is true for a code in those tables, a macrolanguage or one of its members, and `mul`/`und`); a no-language want (`xx`) drops the audio check; an empty set = no audio check); corrupt/mismatch → blacklist, unknown → accept (`observe` flags such a release `quality.unverified`; the upgrade pass never adopts one); a truncated/under-fetched ranged read → `Transient` (defer + retry, **not** blacklisted).
The MKV parser reads `LanguageBCP47` (0x22B59D, primary subtag) and lets it override the legacy `Language` element (RFC 9559); the `eng` default applies only when neither element is present.
A track that gets the default has `Track::assumed` set; an MP4 track never has.
`verify` does not read the flag, so a fetch takes such a track as English; `languages::judge`, which judges a file already in the library, treats it as weaker evidence (`languages.md`).
`wanted_sound` gives the set of audio languages the check accepts, or `None` when there is no audio check; `languages::judge` uses it too.
`Track` and `TrackKind` are serialised with serde, since a stored reading holds tracks: a variant or field that is renamed breaks the readings already stored.
The MKV parser caps the top-level **Segment** to the fetched buffer: a real Segment declares the size of the WHOLE (multi-GB) file, far beyond the 4 MB front read, so its declared end is matched **before** the overrun guard — otherwise the probe wrongly deferred (`Transient`) on essentially every large MKV.
A `Tracks` element whose declared size runs past the fetched buffer is `Transient` even when the cut lands exactly on a TrackEntry boundary, so the targeted recovery fetch runs and the probe never judges a partial track list.
MKV `Language`/`LanguageBCP47` strings are cut at the first NUL byte (RFC 8794 §13 NUL padding) before decoding and trimming, so a padded `jpn\0` reads as `jpn`.
Symmetric to the MP4 large-`moov` recovery, a `Transient` from a Segment child that runs past the front window (a large `Attachments`/`Void`/cover-art block **before** `Tracks`, a `Tracks` element bigger than 4 MB, or a child whose header (id or size vint) the edge of the window cuts, which with a full front read the file's layout repeats on every re-probe) triggers ONE larger targeted fetch (`front_mkv_tracks_extent`, up to `MAX_PROBE_FETCH`) and a re-parse — instead of re-fetching the same 4 MB forever and blacklisting a valid release after the verify deadline (an overrun past the cap, or a `Tracks` still out of reach in the full 8 MB recovery read, e.g. behind a second large pre-`Tracks` block, is accepted-as-unknown rather than churned; a recovery body shorter than 8 MB stays `Transient`).
A **non-faststart MP4** (`ftyp`, `free`, a huge `mdat`, then the `moov` at EOF — no `moov` in the front window) is read at the `moov`'s **exact offset**: `front_mp4_next_box_offset` returns the declared end of the first front box that overruns the window (the `mdat`), and ONE targeted read of `[offset, offset + MAX_PROBE_FETCH)` is parsed for the tracks.
Previously only the 4 MB suffix was tried, which rarely starts on a box boundary, so such files were accepted-as-unknown (`TracksNotFound`) with no language check.
Any failure of the targeted read/parse (a `moov` larger than the 8 MB cap, a size-0 "to EOF" `mdat`, a `416` because the `mdat`'s size lies, garbage) falls back to the old suffix attempt unchanged — it can never introduce a new defer-forever (`Transient`) loop.
The front (offset-0) fetch accepts a **`200 OK`** as well as `206` — a CDN that ignores the `Range` header and streams from byte 0 (**TorBox** does this; Real-Debrid replies `206`) still yields the first window; we read up to `FRONT` bytes then drop the connection.
Requiring `206` made every TorBox probe defer forever even though playback worked (`dav_fs::fetch_cdn_range` already accepted the offset-0 `200`).
A failed fetch is `Transient`, except that a 429 is `Busy`, a 403, 404 or 410 is `Refused`, and a 401, a 402 or a lost connection is `NotReached` (`a_failed_fetch_tells_a_busy_cdn_and_a_refused_address_from_the_rest`).
A CDN that was reached and took too long is `Transient`.
A fetch's check treats all four alike, and the reading job takes `NotReached` as `Transient` and tells the others apart (`acquire.md`, `language_check.md`).
The upgrade pass holds `Busy` and `NotReached` against no release (`upgrade.md`).
A failed read of a trailing `moov` gives none of them, whatever its status, since the suffix read that follows gives the answer (`a_refused_read_of_a_trailing_moov_leaves_the_answer_to_the_suffix`).
The suffix/tail fetch and the targeted trailing-`moov` read still require `206` (a `200` returns the head, not the requested offset).

## The video

`probe_tracks`, `parse_mkv_tracks` and `parse_mp4_tracks` answer a `Probed`: the tracks and a `Video`, read from the same bytes with no request more (rule 14 of the points design).
A `Video` has the codec, the picture and the size of the image, and leaves out what the container does not say.
Only the container's own fields are read, but for the picture of HEVC, so a file that leaves them out is judged by its name.

| | MKV | MP4 |
|---|---|---|
| Codec | `CodecID`: `V_MPEGH/ISO/HEVC`, `V_AV1`, `V_MPEG4/ISO/AVC`, and any other is `Another` | The first sample entry of `stsd`: `hvc1`, `hev1`, `dvh1` and `dvhe` are HEVC, `av01` and `dav1` AV1, `avc1` and `avc3` H.264, and any other is `Another` |
| Size | `PixelWidth` and `PixelHeight` in `Video` | The width and height of the sample entry |
| Transfer | `TransferCharacteristics` in `Video`'s `Colour` | A `colr` box of the type `nclx` |
| Transfer of the stream | The parameter set in `CodecPrivate`, for HEVC whose container states no picture | The one in `hvcC`, likewise |
| Dolby Vision | A `BlockAdditionMapping` of the type `dvcC` or `dvvC` | A `dvcC` or `dvvC` box |

A Dolby Vision record decides the picture before the transfer does.
The high four bits of its fifth byte say which other picture the file has: 0 is `DolbyVisionOnly`, and any other `DolbyVisionWithHdr10`, whatever that picture is.
Without a record, transfer 16 is `Hdr10`, 18 is `Hlg`, and 1, 4 to 8, 11 and 13 to 15 are `Sdr`.
Any other transfer says nothing (`an_mkv_says_its_codec_picture_and_size`, `an_mp4_does_too`).

Most MKVs state no transfer: 2,600 of the 3,159 files of the owner's library did not, and eight of those were HDR10 with nothing in their names.
An HEVC stream states it for itself in its sequence parameter set, which both containers hold in the description of the track, so `probe/hevc.rs` reads it there, from the bytes that were fetched already (`a_stream_states_its_transfer_characteristics`).
It stands near the end of the set, after parts that are there or not, so the whole set is gone through (`the_transfer_is_found_behind_every_optional_part`).
A container that states a picture is believed before the stream (`a_file_has_the_picture_of_its_stream_where_the_container_states_none`).
Where neither states a transfer the picture is `Sdr`, as a player shows it, and `Video::unstated` is set, since an old file can hold Dolby Vision that its container leaves out and its name gives (`languages.md`).
So it is where the stream states 14 or 15, the transfers of BT.2020 without HDR, which one in HLG gives for old players while it says HLG beside its pictures, where DMM does not read.
The picture stays unknown for another codec, and for a file whose description holds no parameter set or one that cannot be read.
HDR10+ is not in the part the probe reads, so such a file reads as `Hdr10`.

A track that holds a still image, such as a cover, is not the video.
Of several others the one with the most pixels is, since the second layer of Dolby Vision profile 7 can be a smaller track of its own (`a_cover_picture_is_not_the_video`).

The languages of a file are never lost to its video.
Whatever is wrong inside the description of a video track leaves an empty `Video` for the file and the tracks as they are (`a_cut_or_broken_video_element_leaves_the_languages_read`).
A second video track that can be read does not stand in for a broken one, which may be the larger.
Every element and box is read within its parent, and each step moves on by at least its head, so no value makes the parse read outside the fetched bytes or loop (`no_changed_byte_and_no_cut_stops_the_parse`).

`Video::resolution` gives the higher of the resolutions the width and the height stand for: 3,000 wide or 1,944 high is 2160p, 2,300 or 1,296 is 1440p, 1,700 or 972 is 1080p, 1,100 or 648 is 720p, 900 or 520 is 576p, and less is 480p.
The heights are a tenth below the full ones, since a film can have bars taken off all four sides, as one of 1424 by 992.
An image at least three times as wide as it is high, or higher than it is wide, is a film in 3D with a picture for each eye, and has the resolution of one of them: 3840 by 1080 is 1080p.
A size below 64 both ways is a broken one and says nothing.
A film stored without its black bars at 1920 by 802 is therefore 1080p (`the_size_gives_the_resolution`).
`Video` is stored with a reading, so the rule about renamed fields and variants holds for it too, and for `points::Codec` and `points::Picture`.

## The sound

Each sound `Track` has the `format` and the `channels` its container gives, read from the same bytes (rule 37 of the points design, `an_mkv_says_the_format_and_the_channels_of_its_sound`, `an_mp4_says_the_format_and_the_channels_of_its_sound`).
Either is `None` where the container does not say it, and for every other track.
The headers of the sound itself are not read, so an MKV never says that TrueHD is Atmos or that DTS is DTS:X, and seldom that it is DTS-HD MA.
The DD+ of an MKV is the exception ("Atmos in the DD+ of an MKV" below).

In an MKV the format is the `CodecID`:

| `CodecID` | Format |
|---|---|
| `A_TRUEHD` | `TrueHd` |
| `A_EAC3` | `DdPlus`, or `DdPlusAtmos` when its sound says so |
| `A_AC3` and its variants | `Dd` |
| `A_DTS/LOSSLESS` | `DtsHdMa` |
| `A_DTS` and its other variants | `Dts` |
| `A_AAC` and its variants | `Aac` |
| `A_FLAC`, `A_ALAC`, `A_PCM/…`, `A_MLP`, `A_TTA1`, `A_WAVPACK4` | `Lossless` |
| `A_MS/ACM`, `A_QUICKTIME` | not said, since another field holds it |
| any other | `Another` |

The channels are the `Channels` element of `Audio`, and 1 when `Audio` leaves it out, which is its default.
A track with no `Audio` element says nothing of them.

In an MP4 the format is the type of the first sample entry of `stsd`:

| Entry | Format | Channels |
|---|---|---|
| `ac-3` | `Dd` | the coding mode in `dac3` |
| `ec-3` | `DdPlus`, or `DdPlusAtmos` when `dec3` has the flag for it | the coding mode in `dec3`, with the further channels it names |
| `mp4a` | `Aac`, or what the object type in `esds` says: `Dd`, `DdPlus`, `Dts`, `DtsHdMa`, or `Another` for MP3 and the like | the AAC configuration in `esds` |
| `dtsc`, `dtse`, `dtsh` | `Dts` | the entry |
| `dtsl` | `DtsHdMa` | the entry |
| `dtsx`, `dtsy` | `DtsX` | the entry |
| `mlpa` | `TrueHd` | the entry |
| `alac`, `fLaC` and those of PCM | `Lossless` | the entry |
| `Opus`, `.mp3`, `ac-4` and a few more | `Another` | the entry |
| `enca`, whose format is in another box, and any type not listed | not said, so a name can still say it | the entry |

Where such a box is missing or does not say them, the channels are the entry's own.
A count of 1 or 2 there says nothing for a track of any format but `Lossless` and `Another`, because many programs write 2 for all of them.
HE-AAC with one channel can be played as two, which only the stream shows, so its channels are not said.

`A_DTS`, `dtsc`, `dtsh` and the `esds` type 0xA9 can be the core of DTS-HD MA or DTS:X, which a name then says.
`A_DTS/EXPRESS`, `dtse` and the `esds` types 0xAA (DTS-HD HRA) and 0xAC (DTS Express) cannot, and set `Track::plain_dts` (`dts_express_and_hra_say_which_dts_they_are`).
An entry of QuickTime's second layout is read without its boxes, and one of the third without channels either.

Whatever is wrong inside the description of a sound track costs only its format and its channels, and never a language or another track (`a_cut_or_broken_sound_track_leaves_the_languages_and_the_others_read`).
Both are stored with the track, so the rule about renamed fields and variants holds for `points::Sound` too (`a_stored_track_may_lack_its_sound`).

### Atmos in the DD+ of an MKV

DD+ carries Atmos as extra data in its frames, and a flag at the end of a frame's header says that it is there (ETSI TS 103 420).
An MP4 repeats the flag in `dec3`, and an MKV repeats it nowhere, so `probe/dd_plus.rs` reads it from the frames.

`dd_plus::is_atmos` goes through the clusters of the bytes that were fetched for the tracks, with no request more, and looks at the first whole block of each `A_EAC3` track (`an_mkv_says_whether_its_dd_plus_is_atmos`).
In 27 files of the owner's library that block started within the first 0.7 MB, and the answer was that of ffprobe for every track.
It looks at every frame of the block, because a disc's DD+ can start with a frame of plain DD for old receivers and have the flag in the frame after it.
The fields before the flag are there or not by the ones before them, so the whole header is gone through (`the_flag_is_found_behind_every_optional_field`).
A block can hold several frames, whose sizes stand before them in one of three ways (lacing).
A file that leaves out the bytes all frames start with has them put back (`a_start_that_is_left_out_is_put_back`).

With the flag the format of the track is `DdPlusAtmos`.
Without it the format stays `DdPlus` and `Track::plain_dd_plus` is set, so no name makes the track Atmos (`languages.md`).
Neither is set, and a name counts as before, when the fetched bytes end before the first block, as behind fonts of several megabytes, when the track is compressed or encrypted, or when its frames cannot be read (`a_file_cut_before_its_sound_says_nothing_of_atmos`).
None of these costs a track or its language.
At most 64 tracks of a file are looked for (`dd_plus::MOST_TRACKS`), since each block is held against all of them.

### A commentary

`Track::commentary` is set on a sound track of an MKV that is a commentary: its `FlagCommentary` (0x55AF) is 1, or its `Name` (0x536E) holds the word "commentary" in any case (`an_mkv_says_which_sound_is_a_commentary`).
Only the whole word counts, so "Commentaryless" and "Commentaries" do not, and a flag of 0 does not outweigh the name.
A broken flag or a name that is no text says nothing.
The name is neither stored nor logged.
Where every sound track of a file says it is a commentary, none is taken as one (`a_file_of_commentaries_alone_has_none`).
A subtitle track is never marked, nor is a track of an MP4.

`Track::is_sound` is the test for a sound track to watch the film by, which a commentary is not.
`verify` asks it, so a Russian release with an English commentary fails the check of a film wanted in English (`a_commentary_passes_no_check`), and so do `languages.rs` and a copy's page wherever they look for the sound of a file.
