# `release.rs`

`RawCandidate` → `ReleaseInfo` parser (resolution, codec, picture, size (Torrentio's `💾` size first, else the first bare `<n> MB/GB/TB` token of 50 MB or more not glued to a preceding word or number nor to a following letter or digit (`DD5.1.TBS` is no 1 TB release; `_`, `.`, `-` and spaces end it on both sides, so `Movie_2020_4.7GB_x264` reads 4.7 GB), never a `TB+` cached marker), seeders, cached flag, source tier).
`search_result_shows_a_set` tells from a search result that its torrent holds several films (rule 35): the result names a file inside the torrent, and that file's name and the torrent's name clean to different titles (`identification::clean_name`).
Torrentio's description starts with the torrent's name, and only when the file the result plays is a part of the torrent is the next line that file's path, which ends in `behaviorHints.filename`.
A result without that line names no file inside the torrent and shows no set: a single film's file is often named in another language than its torrent, or shorter, and in Torrentio's answers for two films 88 of the 674 results without the line would otherwise have read as sets.
The file's own name is cleaned, not its folder's or the torrent's, so a numbered film of a collection (`22 - Quantum of solace.mkv` in `James Bond Ultimate Collection`) reads as itself.
A file smaller than a feature (700 MB, `acquire::FEATURE_MIN_BYTES`, by the result's `💾` size, which on such a line is the file's own) shows no set: Torrentio lists extras such as `The Making of Back to the Future Part II.mkv` as streams of their own, and a torrent whose films are all that small is no set by rule 36 either.
A film beside its extras has the line too, and reads as a single film when its name and the torrent's clean alike; one whose torrent is named in two languages (`Назад в будущее 2 / Back to the Future 2`), or numbers the sequel another way (`Part II` against `2`), reads as a set, and is then tried after the other single-film releases.
The fixtures of its tests are streams from those answers, with only `sources` cut.
`parse` reads its `\b`-bounded tags (resolution, cam and source tags, language words, `multi`) from the text with `_` mapped to `.` (the regex crate's `\b` counts `_` as a word character), so `Movie_2019_2160p_UHD_BluRay_x265` reads as 2160p BluRay; the size, seeders and cached marker read the original text.

`parse` reads the codec and the picture as the kinds of `points.rs`, and `ReleaseInfo::kinds` gives them with the resolution and the source (`points.md`).
Each is `None` when the name states none.
The first line that applies decides (`a_name_gives_its_codec_and_picture`):

| The name says | Codec |
|---|---|
| `x265`, `h265`, `h.265`, `h_265` or `hevc`, also inside a word (`DDP5.1H.265`); `h 265` or `h-265` as a token | `Hevc` |
| `av1` as a token | `Av1` |
| `x264`, `h264`, `h.264`, `h_264` or `avc`, also inside a word; `h 264` or `h-264` as a token | `H264` |
| `xvid`, `divx`, `mpeg2`, `mpeg-2`, `vc-1` or `vc1` as a token | `Another` |

| The name says | Picture |
|---|---|
| Dolby Vision and any of the pictures below | `DolbyVisionWithHdr10` |
| Dolby Vision alone, and the file is from a BluRay or a Remux, whose discs always carry an HDR10 picture (rule 13 of the points design) | `DolbyVisionWithHdr10` |
| Dolby Vision alone, and the file is from any other source or from none its names give | `DolbyVisionOnly` |
| `hdr10+`, `hdr10plus` or `hdr10p` | `Hdr10Plus` |
| `hlg` as a token | `Hlg` |
| `hdr`, also glued to another tag (`2160pHDR`) but not in `HDRip`, in `HDRezka` or in any word with `hdrem` (`HDRemux`, `UHDRemux`, `HDRemastered`) | `Hdr10` |
| `sdr` as a token | `Sdr` |

A token has no letter or digit on either side, so `[DV HDR10]` holds `dv` and `DVDRip` does not.
A name says Dolby Vision with `dv` as a token, with `dovi` at the start of a word (`DoViHDR10`, but not `Ludovic`), or with `dolby` and `vision` joined by a space, a dot, a hyphen, an underscore or nothing.

`NamedKinds` reads the codec and the picture from several names: the file's own, then its folders', the nearest first, then the release's (rule 15).
Each comes from the nearest name that states it.
What Dolby Vision alone is depends on the nearest source any of the names gives, whichever of them says Dolby Vision (`dolby_vision`).
A file named only `DV` in a BluRay release is `DolbyVisionWithHdr10` (`dolby_vision_alone_is_what_the_nearest_source_makes_it`), and `Show.S01E01.WEB-DL.mkv` in a release named `Show.S01.DV.BluRay` is `DolbyVisionOnly` (`a_web_file_in_a_dolby_vision_disc_release_is_dolby_vision_only`).
A mention of HDR in any of the names, HDR10+ and HLG included, comes before the source, so `Film.DV.mkv` in a WEB release named `DV HDR` is no `DolbyVisionOnly` (ruling 13 of the points plan, `dolby_vision_alone_takes_the_mention_of_hdr_of_a_farther_name`).
A bare `web` word in a name with no other tag, such as `Charlotte's Web.mkv`, is a title there, and no source.
`parse` asks the same of a search result: the source nearest to its file is that of the file's name and its folders, and only then that of all the names together (`a_search_result_has_the_picture_the_source_of_its_file_decides`).
`ReleaseInfo::source` stays the one all the names give, so such a result is a BluRay in Dolby Vision only.
`NamedKinds` also says whether any of the names says HDR10+, which decides what a file that reads as HDR10 is (`languages.md`).

`parse` also reads the format of the sound and its channels (`ReleaseInfo::sound` and `channels`, rules 35 and 36 of the points design).
Nothing compares by them yet, and `Kinds` does not hold them.
Each is `None` when the name does not say it (`a_name_gives_its_sound_and_channels`):

| The name says | Sound |
|---|---|
| Atmos with `TrueHD` | `TrueHdAtmos` |
| Atmos with one of the spellings of DD+, or `DDPA` | `DdPlusAtmos` |
| Atmos with neither, `DD Atmos` among them | `TrueHdAtmos` from a BluRay or a Remux, `DdPlusAtmos` from any other source |
| `DTS:X`, `DTS-X`, `DTSX` | `DtsX` |
| `TrueHD`, or `THD` with Atmos or channels after it | `TrueHd` |
| `DTS-HD MA`, `DTS-MA`, or `DTS-HD` alone | `DtsHdMa` |
| `FLAC`, `ALAC`, `PCM`, `LPCM` | `Lossless` |
| `DDP`, `DD+`, `DD-Plus`, `EAC3`, `E-AC-3`, `EC3`, `Dolby Digital Plus` | `DdPlus` |
| `DTS`, `DTS-ES`, `DTS-HD HRA` | `Dts` |
| `AC3`, `AC-3`, `Dolby Digital`, or `DD` with channels after it | `Dd` |
| `AAC`, `HE-AAC` | `Aac` |
| `MP3`, `MP2`, `Vorbis`, `WMA`, `AC-4`, or `Opus` among the tags of its line or with channels after it | `Another` |

A tag starts a word, and no letter follows it, so `HDTS` is no DTS and `DTS-HDChina` is DTS from a group.
The `X` of a codec written apart, as in `DTS.X.264`, makes no DTS:X.
A format can also be a word of the title, as in `The.DTS.Story.2019` or `Atmos.2020`.
So where a year or an episode comes after it on its line, it counts only when one also comes before it, or a resolution, source or codec tag does, or when it stands in brackets or has channels right after it (ruling 4 of the plan for sound and channels).
A title with no year and no episode after it, such as `The.DTS.Story`, therefore gives DTS, which ends once the file is read.
A year or an episode that comes after such a tag says nothing of the title, so `Movie.Name.AC3.DVDRip.2005.avi` gives DD (ruling 4, as extended).
A real format with the year straight after it, as in `Movie.Name.AC3.2005.DVDRip.avi`, is lost.
`a_path_gives_the_sound_its_names_have` holds names of many shapes.
`Opus` is a word too common for that and always needs such a tag before it, or channels after it.

A name that gives several formats counts as the first in the order of `points::Sound`, which is that of the Settings page.
`ReleaseInfo::dts` keeps which kind of DTS it gives, whichever format comes first: `DTS-HD.MA.TrueHD.7.1.Atmos` counts as `TrueHdAtmos` until its file is read, and a DTS track of the file is then `DtsHdMa` (rule 37, `languages.md`).

The channels are two numbers right after a format (`DDP5.1`, `DDP5 1`, `TrueHD Atmos 7.1`), a number with `ch` (`6CH`, `5.1ch`), or two numbers on their own.
Those on their own count only after the first resolution, source or codec tag of their line, with no letter or digit glued to them, no year beside them and no two more digits after them, so `Area 5.1`, `Show.S05.1of6`, `5.1.2024` and `5.1.24` give none.
Two digits that are a depth or a rate are no day, so `5.1 10-bit`, `5.1 60 fps` and `5.1 23.976` keep their channels.
Nor do they after a word that says they are another number, such as `IMDb 7.1` or `Part.2.1`.
Neither do two numbers in front of a unit, such as the `5.1 GB` or the `5.1 ГБ` of a search result (`the_size_of_a_search_result_is_no_channel_count`).
Of several counts the one after the format that counts is taken, and where that has none, the greatest in the name.

The file's own name comes first, then its folders' and the release's, for the format, the kind of DTS and the channels each on its own (`the_sound_comes_from_the_nearest_name_that_gives_it`).
`NamedSound::or` joins them: Atmos alone is of the format a farther name gives, and else the nearest source decides, as for Dolby Vision.

`QualitySummary` holds the codec, the picture, the sound, the kind of DTS and the channels of a copy's names.
`QualitySummary::of` takes them from the release's name, and `tasks::mirror_quality` from the file's, its folders' and the torrent's, all through `NamedKinds`.
`QualitySummary::of_candidate` is the quality a search result is compared at: that of `of`, or of the file when DMM read the release before.
A record never holds it, so what a record says stays what the names say.
A quality written before the codec and the picture were read has neither, and one written before the sound was read has neither format nor channels; the quality backfill fills both pairs (`tasks.md`).
`hdr10_from_disc` says that the picture is `DolbyVisionWithHdr10` for the disc of the release alone, with no name that mentions HDR.
The record keeps it, since a file of that release whose own name says WEB is `DolbyVisionOnly`.
A record without it counts as one whose name mentions HDR, and the build before ignores it.
`image_resolution`, `kinds_due` and `named_sound` are set only on the qualities `languages::Judged::as_judged` hands out, and are never stored (`a_stored_quality_may_lack_its_kinds_and_never_holds_what_is_read_for_a_pass`).
On those qualities `sound` and `channels` are the ones of the track that counts (`languages.md`).
`QualitySummary::kinds` gives the six kinds, with `image_resolution` before the resolution a name gives.
Points are never stored.
A quality is still written with a `score`, because the build before the points cannot read a record without one, and replaces copies by it (`a_quality_the_build_before_can_read_is_written` in `store.rs`).
The number is the one that build works out from what the record holds: 1,000,000 for a ready release, the tier of its source, 100 for each line of its resolution and 5,000 for HEVC (ruling 32 of the points plan, `a_quality_is_written_with_the_score_the_build_before_gives_it`).
With 0 there, going back to that build would let it replace a good copy with a worse one.
This build does not read a stored score.

`hard_filter` drops the releases that are never fetched, in this order: a camera recording (`Cam`: cam, telesync and screener sources), one that states a ruled-out kind (`RuledOut`), and one that is neither ready nor shared (`NotReadyNoSeeders`).
A resolution is ruled out by its kind, so with 2160p on "Never" a release named 1200p counts as 1080p and stays, and one named 4320p counts as 2160p and is dropped (ruling 164 of the points plan).
For a release DMM read before, the kind comes from the file: from its own name where that gives a resolution, or from the size of its image where no name gives one (`a_resolution_on_never_drops_a_release_by_its_name_or_by_its_image`, and `the_resolution_of_the_file_read_is_held_against_never` in `languages.rs`).
A release that says nothing of one of the six kinds is not dropped for it (`a_release_of_unknown_kind_is_not`).
For the first of them, the bare cam markers (`cam`/`tc`/`scr`/`screener`/`r5`/`ts`) and the bare `WEB` source token count only in a line's tag part (after its first year, SxxEyy or `Season N` token, or the whole line when it has none; the bare `WEB` token also counts only when the text names no other source (`hdtv`/`pdtv`/`sdtv`/`tvrip`/`dvdrip`, `NON_WEB_SOURCE_TAGS`), since a show line's tag part and a pack's file line hold the episode title, so `S01E05.Web.of.Lies.720p.HDTV` stays HDTV; for the bare cam markers on a show line, i.e. one with an episode code, only from the first resolution/source/codec tag after the code, or, when no such tag follows (a pack's file line such as `S02E03 - Hidden Cam.mkv`), only in the token right after the code and only when it is the line's last token bar a container extension (`S01E01.CAM`, `S01E01.CAM.mkv`, but not `S01E05 - Cam Girl.mkv`), so an episode title such as `S02E03.Nanny.Cam.720p` isn't cam-rejected) or inside a bracket group, so a title word (`Cam (2018)`, `Body Cam`, an episode titled `Hidden Cam`, `Charlotte's Web`) doesn't cam-reject every release or make an HDTV release WEB; the unambiguous tags (`HDCAM`, `CAMRip`, `HDTS`, `TELESYNC`, `TELECINE`, `DVDScr`, `WORKPRINT`, …) count anywhere.

`rank` orders what is left, best first, by `rank_key`, which is the only order of search results: `acquire`, the upgrade engine, its pack rankers and the release list all use it.
The key compares five things in this order (rules 9 to 11 of the points design):

1. the release is ready at the debrid service (`a_ready_release_comes_before_one_with_more_points`);
2. its name does not give only sound in other languages (`another_language_comes_last_among_the_ready`), and its file is not known to be under 50 MB (`a_release_too_small_to_be_one_comes_last_among_the_ready`);
3. its points, by its name, or by its file when DMM read the release before (`languages::as_read`);
4. its source is known;
5. a sum for equal points: 2,000 for a file DMM can check, 200 for each GB up to 3,000, and 2 for each of those who share it up to 2,000, with 4,000 taken off a file under 50 MB or over 80 GB (`equal_points_fall_back_to_size_and_seeders`).

A file under 50 MB is a sample or a fake, whatever its name says, and nothing checks a file's size once it is added (ruling 33 of the points plan).
It is not dropped, since a short film can be that small, but like a release in another language it never takes the place of a copy (`comes_last`).
The size is the one the search marks as that of the file it names.
A bare size under 50 MB in a release's name is one episode's (`x265.40MB`), so it is not taken for the size of the release.

Two releases of an equal key keep the order the search gave them.
The fourth and the fifth never decide a replacement, which `points::improvement` does.

**Audio-language tagging** (feeds `rank_key`'s second place: a release whose tags match none of a concrete `Lang`/`AnyOf` requirement comes after the others, never for a raw `Original`; never an exclusion — the probe is the real gate): separator-bounded full language names **and** 3+-letter scene abbreviations (`eng`/`rus`/`ita`/`ger`/`deu`, the French `fre`/`fra`/`vff`/`vfq`/`vfi`/`truefrench`, `spa`/`esp`/`castellano`/`latino`, `por`/`dublado`, `pol`, `jpn`, `kor`, `hin`, `ukr`, …) in `LANG_WORDS`, plus Torrentio's regional-indicator **flag emoji** (🇷🇺→`rus`, 🇬🇧/🇺🇸→`eng`, 🇮🇳→any of `hin`/`tam`/`tel`/`mal`/`kan` (Torrentio uses it for Hindi, Tamil and Telugu), … via `flag_languages`/`FLAG_LANGS`, ISO 639-2/B).
Never 2-letter tokens (they collide with ordinary words) and never subtitle-only markers (`vostfr`, `napisy`, `subs`).
A language word **adjacent to a whole subtitle-marker token** (`sub`/`subs`/`subbed`/`subtitle(s)`/`hardsub`/`softsub`) is a subtitle language and is not tagged: suffix form `[ENG SUB]`/`Eng.Subs`, prefix form `SUB.ITA`/`Subtitles: English` (and the run it starts, `Sub.ITA.ENG`) — unless the marker introduces the next language word (`iTA-ENG.Sub.ITA`: ENG stays audio).
So a subtitle tag neither puts a release last (Japanese title + `[ENG SUB]`) nor saves one from it (`KOREAN…ENG.SUB`).
The predicate, `wrong_audio_language`, compares with `probe::lang_eq` and never applies when a wanted language is "no language" (TMDB `xx`).
A separator-bounded `multi` tags the `mul` multi-audio wildcard **except** when directly followed by such a marker (Torrentio's `Multi Subs` = several subtitle languages); a word merely starting with `sub` doesn't count, so `MULTi.SUBFRENCH` still tags `mul`.
Known limitation: a title containing a language word (`The Italian Job`, `The Danish Girl`) tags it on every release of that title.
A flag can name a subtitle language (a VOSTFR release shows 🇫🇷), so a mis-tagged release takes a ranking hit but stays acquirable.
Two copies are compared in `points.rs`, by what their `QualitySummary` records (`points.md`, "Comparing two copies").
`QualitySummary::of` asks no hard filter, so the quality of a file of a resolution on "Never" keeps its resolution.
`QualitySummary::label` gives the short text the UI shows: a resolution (`4K` from 2160, `1080p`, `720p`, otherwise `SD`) followed by a source tier (`Remux` from 8000, `BluRay` from 6000, `WEB` from 3000, `HDTV` from 1000), such as `1080p BluRay`.
A part that is not known is left out, and a summary with neither is `Unknown quality`.
`Holds` says what a release holds of the title it was searched for, for the release list and a pick (`picking.md`): `Film`, `ThisEpisode`, `Season(n)`, `Seasons(first, last)`, which cannot be picked, or `Unknown`.
`holds_of` reads it from a search result: `Film` when no episode was searched; otherwise `Seasons` when the torrent's name (the first line of the description) names several seasons (`vfs::season_span`: `Show.S01-S04`, `Seasons 1 to 4`, `Show.S01.S02`), `ThisEpisode` for a single episode (`upgrade::is_single_episode_stream`), `Season(n)` for a pack (`upgrade::is_pack_stream`) whose season token is `n` and whose name carries no episode code (`vfs::parse_se_all`), and `Unknown` for anything else.
A range or a handful of episodes (`S01E01-E05`, `S01E01E02`) is `Unknown`: it is no whole season, and its name does not say which episodes of the season it lacks.
The seasons in a name are the search's and those `holds_of` answers are TMDB's, so for a show with a translation it is given the `Numbering` and asks `Numbering::named_seasons` (`numbering.md`).
Two of the search's seasons can then be one `Season` (`a_name_of_two_search_seasons_can_be_one_season`).
A pack of one of them alone is `Unknown`, and `part_of` gives the TMDB season it is part of.
A pack of a season TMDB lists no episode of is `Unknown` with no `part_of`, whatever season TMDB has under that number (`a_season_tmdb_does_not_list_holds_nothing_known`).
`ReleaseInfo::name` is the release's name as the release list shows it: the first line of the description, which is Torrentio's name of the release; when the description has none, the name of the file the result plays (`behaviorHints.filename`); and otherwise empty.
The result's own `name` is the addon's label (`Torrentio\n4k`), which names no release, so it is never used.
`dropped_by_settings_alone` says whether only a "Never" an admin set drops a release: it is no camera recording, and it is ready or shared.
Such a release is the one an admin may pick anyway (`releases.md`).
