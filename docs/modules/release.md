# `release.rs`

`RawCandidate` → `ReleaseInfo` parser (resolution, codec, picture, size (Torrentio's `💾` size first, else the first bare `<n> MB/GB/TB` token not glued to a preceding word or number nor to a following letter or digit (`DD5.1.TBS` is no 1 TB release; `_`, `.`, `-` and spaces end it on both sides, so `Movie_2020_4.7GB_x264` reads 4.7 GB), never a `TB+` cached marker), seeders, cached flag, source tier).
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
| Dolby Vision alone, from a BluRay or a Remux, whose discs always carry an HDR10 picture (rule 13 of the points design) | `DolbyVisionWithHdr10` |
| Dolby Vision alone, from any other source or from none the name gives | `DolbyVisionOnly` |
| `hdr10+`, `hdr10plus` or `hdr10p` | `Hdr10Plus` |
| `hlg` as a token | `Hlg` |
| `hdr`, also glued to another tag (`2160pHDR`) but not in `HDRip`, in `HDRezka` or in any word with `hdrem` (`HDRemux`, `UHDRemux`, `HDRemastered`) | `Hdr10` |
| `sdr` as a token | `Sdr` |

A token has no letter or digit on either side, so `[DV HDR10]` holds `dv` and `DVDRip` does not.
A name says Dolby Vision with `dv` as a token, with `dovi` at the start of a word (`DoViHDR10`, but not `Ludovic`), or with `dolby` and `vision` joined by a space, a dot, a hyphen, an underscore or nothing.

`NamedKinds` reads the codec and the picture from several names: the file's own, then its folders', the nearest first, then the release's (rule 15).
Each comes from the nearest name that states it.
Dolby Vision alone in a name that gives no source is asked about by the nearest source any of the names gives, so a file named only `DV` in a BluRay release is `DolbyVisionWithHdr10` (`dolby_vision_alone_is_what_the_nearest_source_makes_it`).
A mention of HDR in a farther name, HDR10+ and HLG included, makes it that too, so `Film.DV.mkv` in a WEB release named `DV HDR` is no `DolbyVisionOnly` (ruling 13 of the points plan, `dolby_vision_alone_takes_the_mention_of_hdr_of_a_farther_name`).
A folder's bare `web` word is a title there, and no source.
`NamedKinds` also says whether any of the names says HDR10+, which decides what a file that reads as HDR10 is (`languages.md`).

`QualitySummary` holds the codec and the picture of a copy's names.
`QualitySummary::of` and `of_owned` take them from the release's name, and `tasks::mirror_quality` from the file's, its folders' and the torrent's, all through `NamedKinds`.
A quality written before they were read has neither, and the quality backfill fills it (`tasks.md`).
`image_resolution` and `kinds_due` are set only on the qualities `languages::Judged::as_judged` hands out, and are never stored (`a_stored_quality_may_lack_its_kinds_and_never_holds_what_is_read_for_a_pass`).
`QualitySummary::kinds` gives the four kinds, with `image_resolution` where no name gives a resolution.
Nothing compares two copies by any of these yet.

`score`/`rank` with quality prefs; hard-filters the resolution ceiling, cam/telesync/screener sources, **and uncached zero-seeder releases** (quality/availability floor), where the bare cam markers (`cam`/`tc`/`scr`/`screener`/`r5`/`ts`) and the bare `WEB` source token count only in a line's tag part (after its first year, SxxEyy or `Season N` token, or the whole line when it has none; the bare `WEB` token also counts only when the text names no other source (`hdtv`/`pdtv`/`sdtv`/`tvrip`/`dvdrip`, `NON_WEB_SOURCE_TAGS`), since a show line's tag part and a pack's file line hold the episode title, so `S01E05.Web.of.Lies.720p.HDTV` stays HDTV; for the bare cam markers on a show line, i.e. one with an episode code, only from the first resolution/source/codec tag after the code, or, when no such tag follows (a pack's file line such as `S02E03 - Hidden Cam.mkv`), only in the token right after the code and only when it is the line's last token bar a container extension (`S01E01.CAM`, `S01E01.CAM.mkv`, but not `S01E05 - Cam Girl.mkv`), so an episode title such as `S02E03.Nanny.Cam.720p` isn't cam-rejected) or inside a bracket group, so a title word (`Cam (2018)`, `Body Cam`, an episode titled `Hidden Cam`, `Charlotte's Web`) doesn't cam-reject every release or make an HDTV release WEB; the unambiguous tags (`HDCAM`, `CAMRip`, `HDTS`, `TELESYNC`, `TELECINE`, `DVDScr`, `WORKPRINT`, …) count anywhere.
The HEVC bonus asks for the codec `Hevc`, and the HDR bonus for `ReleaseInfo::hdr`, which is every picture but `Sdr`.
`score` then ranks by **resolution within the ceiling** (dominant), then source tier (REMUX>BluRay>WEB>HDTV), then bitrate.
`rank` sorts on `score`'s coarse terms first (`coarse_score`: cached, resolution, the wrong-language penalty), then puts a tagged source before an untagged one (`Source::Other`), then the full score (`rank_key`, which the upgrade engine's pack ranker uses too).
At the same cached state, resolution and language state an untagged release (recorded at source tier 0, which the upgrade pass treats as unknown quality and replaces) therefore never outranks a tagged one on its HEVC or bitrate bonuses.
**Audio-language tagging** (feeds `score`'s soft wrong-`AUDIO_LANGUAGE` penalty — applied when a release's tags match none of a concrete `Lang`/`AnyOf` requirement, never for a raw `Original`; never an exclusion — the probe is the real gate): separator-bounded full language names **and** 3+-letter scene abbreviations (`eng`/`rus`/`ita`/`ger`/`deu`, the French `fre`/`fra`/`vff`/`vfq`/`vfi`/`truefrench`, `spa`/`esp`/`castellano`/`latino`, `por`/`dublado`, `pol`, `jpn`, `kor`, `hin`, `ukr`, …) in `LANG_WORDS`, plus Torrentio's regional-indicator **flag emoji** (🇷🇺→`rus`, 🇬🇧/🇺🇸→`eng`, 🇮🇳→any of `hin`/`tam`/`tel`/`mal`/`kan` (Torrentio uses it for Hindi, Tamil and Telugu), … via `flag_languages`/`FLAG_LANGS`, ISO 639-2/B).
Never 2-letter tokens (they collide with ordinary words) and never subtitle-only markers (`vostfr`, `napisy`, `subs`).
A language word **adjacent to a whole subtitle-marker token** (`sub`/`subs`/`subbed`/`subtitle(s)`/`hardsub`/`softsub`) is a subtitle language and is not tagged: suffix form `[ENG SUB]`/`Eng.Subs`, prefix form `SUB.ITA`/`Subtitles: English` (and the run it starts, `Sub.ITA.ENG`) — unless the marker introduces the next language word (`iTA-ENG.Sub.ITA`: ENG stays audio).
So a subtitle tag neither invents a penalty (Japanese title + `[ENG SUB]`) nor cancels one (`KOREAN…ENG.SUB`).
The predicate, `wrong_audio_language`, compares with `probe::lang_eq` and never applies when a wanted language is "no language" (TMDB `xx`).
A separator-bounded `multi` tags the `mul` multi-audio wildcard **except** when directly followed by such a marker (Torrentio's `Multi Subs` = several subtitle languages); a word merely starting with `sub` doesn't count, so `MULTi.SUBFRENCH` still tags `mul`.
Known limitation: a title containing a language word (`The Italian Job`, `The Danish Girl`) tags it on every release of that title.
A flag can name a subtitle language (a VOSTFR release shows 🇫🇷), so a mis-tagged release takes a ranking hit but stays acquirable.
`is_target_improvement` (+ the `Improvement` enum: `None`/`Upgrade`/`Downgrade`) follows the same `score` ordering (strict score gain + a category jump: a higher resolution, or a higher source tier at the SAME resolution — never a same-resolution tier drop, even one that out-scores the owned copy on the HEVC/bitrate bonuses, since consolidation's tier+resolution gate could then fold such singles back into the lower-tier pack (a2) split them from, every visit) so upgrades stay consistent with acquisition and never flip-flop — except that an **`unverified`** cached owned copy is also improved by any cached candidate at `effective_score >=` and `resolution >=` (no category jump needed; converges because the upgrade pass adopts only a probe `Pass`, so the replacement is verified) — and, via the ceiling-aware `effective_score` (heavily penalises an owned copy's score once its resolution exceeds `MAX_RESOLUTION`, so a within-ceiling cached candidate always outscores it), also recognises a **corrective downgrade** when an owned copy sits above a since-lowered ceiling.
An over-ceiling current is corrected by a within-ceiling candidate with a tagged resolution even when its source is untagged; `upgrade::rank_changes` orders tagged sources first, so such a release is adopted only when no tagged one at its resolution qualifies.
**Unknown quality** (`is_unknown_quality`: a resolution or source tier of 0 — untagged — or no recorded quality at all, `QualitySummary::unknown()`) ranks lowest wherever qualities are compared, but a **known resolution stays a floor**: `quality_rank` orders copies by resolution, then source tier, then checked before `unverified` (an untagged axis is 0; score excluded — same rank = same quality; used through `selection::served_rank` / `takes_slot_from` by dedup, the selection repoint and `observe`'s pack slot gate, and directly by dedup's candidate order), and within the ceiling `is_target_improvement` rates any known cached candidate at or above the current's tagged resolution an `Upgrade` over an unknown current (never a lower resolution — that would be an ungated downgrade) and never an unknown candidate over anything.
A copy whose resolution is **above** the ceiling is never unknown (whatever its tier).
`QualitySummary::of_owned` snapshots an owned file's quality bypassing `score`'s hard filters (an over-ceiling file keeps its resolution, scored as if uncapped)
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
`score_parts` takes `score` apart for the release list's "How it scored" (`releases.md`).
It gives the terms that apply, in the order `score` adds them, each with its points: `Ready`, `Resolution`, `WrongAudio`, `Source` (a tagged source), `Hevc` and `Hdr` (when the preferences ask for them), `Container` (one the probe can read), `Seeders` and `Size` (when the result gives them; the size's points are negative for a sample or an absurd size).
The points sum to `score` for every release and preference (`the_parts_add_up_to_the_score`).
A release `score` drops gives its `HardFilter` in place of the parts: `Cam`, `AboveMaxResolution(height)` or `NotReadyNoSeeders`, checked in `score`'s order.
`dropped_for_the_cap_alone` says whether `AboveMaxResolution` is the only one of them that drops a release: `score_parts` drops it for the cap, and it is ready or shared, so it would pass with no cap.
Such a release is the one an admin may pick anyway (`releases.md`).
A release above 2160p, the highest cap, is dropped by the cap alone under every cap, and `QualitySummary::of_owned` records it with the lowest score.
`score` itself is unchanged.
