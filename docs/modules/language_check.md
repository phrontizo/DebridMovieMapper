# `language_check.rs`

The reading job: it reads the sound and subtitle tracks of the library's files that nobody has read, and with them the format and the channels of the sound, the codec, the picture and the size of the image, and stores them.
It adds, deletes and replaces nothing.
The rule numbers are those of the design `docs/superpowers/specs/2026-12-21-checking-unread-files-design.md`, and what the tracks mean is `languages.md`.

A fetch reads the one file it checks, so without this job nobody knows the languages of a torrent added by hand, or of the other files of a fetched pack.

## Which files are due

`due_files` is pure and gives the files to read, in the order to read them.
A file is due when all of these hold:

- It is an MKV or MP4 placed as a film or on an episode, in a `Verified` record that counts (rule 1).
- It has no reading (`Store::try_all_readings`), or one written before DMM read the picture or the sound, before it read commentaries when the file may hide one, before it read whether DD+ is Atmos when the file is an MKV with a DD+ track, or before it read the picture from the stream when the file is HEVC and its container states none (`languages::files_to_see`).
  A reading that does not decode counts as none, so its file is read again, and the new reading replaces the row (rule 11, `a_reading_that_does_not_decode_is_read_again_once`).
- Its title is not leaving, and its release's corrections row, if it has one, decodes (rule 3).
- Its torrent is one the library can serve (`tasks::serving_torrents`): listed as finished and not hidden by the instant repair.
- The torrent's file list has it at the path in the record (`a_file_the_listing_does_not_serve_is_not_due`).
- It is not waiting out a day after three tries (below).

A file that a correction places on a title becomes due the same way (rule 2, `a_file_a_correction_places_becomes_due`).

The files due for their languages come first: those with no reading that `languages::files_to_read` names, whose torrent was added by hand or holds more than one such copy (`every_file_of_a_fetched_pack_but_the_one_checked_is_due`).
Of these, the files of torrents added by hand come before those of fetched ones, and within each the torrent that came to the library last (rule 5).
The files due for their picture alone follow, the torrent that came last first (rule 16 of the points design, `files_never_read_come_before_those_read_without_their_picture`).
They are the files read before DMM read the picture, and the single copies DMM fetched that have no reading (`a_mirrored_mkv_is_due_and_a_fetched_single_comes_after_it`).
A torrent an account move wrote again keeps the time it first came (`TorrentRecord::in_library_since`).
Then come the files that were read for their picture and not for their sound, by a build that did not read it (rule 39 of the points design, `files_due_for_their_sound_alone_come_after_those_due_for_their_picture`).
After those come the files whose DD+ was read before DMM read whether it is Atmos (`languages.md`, `a_file_whose_dd_plus_may_be_atmos_is_read_once_more`).
Last come the files that may hide a commentary or their picture (`languages.md`, `files_that_may_hide_a_commentary_come_after_every_other`).
One read settles all five, so a file due for its picture is never read again for its sound (`one_read_settles_the_picture_and_the_sound`).
Comparisons wait for the files due for their sound alone only while the points of the sound can make a difference (rule 40 of the points design), for the ones whose DD+ may be Atmos only while DD+ and DD+ Atmos differ, never for those that may hide a commentary or their picture, and for the others whatever the points are, so the order stays the same for any points.
`Group` names the five, in this order.

Within each group a file with fewer busy answers and tries with no answer comes first (below).
A file due for its languages with `TRIES_BEFORE_A_WAIT` (3) of them goes behind the files due for their picture, also once it has waited out its day.
Neither ever goes behind the files due for their sound alone for tries with no answer, however many of those are left (`a_file_that_waited_out_its_day_comes_before_those_due_for_their_sound_alone`).
One that was busy more than three times goes behind every other file for `BUSY_SECS` (an hour) after its last busy answer, those that may hide a commentary among them, since it would end every run before they are reached.
Then it is tried in its own place again, and each further busy answer doubles the time, up to a day.
So one that was asked for while the service was throttling waits an hour, and several files that are always busy soon end few runs.
A file that never answers, or is always busy, can therefore end a few runs early and not keep the pictures unread (ruling 16 of the points plan, `a_file_that_is_always_busy_does_not_keep_the_pictures_unread`).

## A run

The scheduler runs `run_once` every `RUN_EVERY` (15 minutes), and nothing wakes it earlier (`scheduler.md`), so a file a correction places is read up to 15 minutes later.
A run asks the debrid service for at most `FILES_PER_RUN` (30) files, one after another (`a_run_reads_thirty_files_one_after_another`).
It holds `AppState::run_gate` for reading and ends at the next file while a switch to another debrid account waits (`a_waiting_move_ends_the_run_at_the_next_file`).
It looks for a waiting switch again between the TMDB lookup of a title and the read of its file, since TMDB can take longer than a switch waits (`a_move_that_comes_while_tmdb_is_asked_ends_the_run_before_the_file`).

It does nothing before first-start setup is finished, or while no provider or no TMDB key is set.
It also does nothing when the records, the lists, the corrections, the readings or the file lists cannot be read, or on a listing that failed or is suspect (`tasks::listing_is_suspect`), and logs why at warn (`a_run_reads_nothing_while_the_readings_cannot_be_read`).
It works out what to read from the records first and lists the account only when there is something, so a library that is read costs the debrid service nothing (`nothing_due_asks_the_provider_nothing`).
A cached file list is used only while the listing still has its torrent id, because a file resolved by an old id gives no address.

`AcquisitionEngine::read_tracks` reads each file (`acquire.md`).
The probe fetches the bytes itself and not through WebDAV, so a read does not count as playback and holds back no upgrade, dedup or removal (`a_read_does_not_count_as_playback`).
The run does not wait for an idle library either, since it deletes nothing.

A run that read something logs one line at info, such as `languages: read 30 file(s): 4 with the wrong sound, 2 without the wanted subtitles, 3 that state no picture; 322 still due`.
The first two counts after the total come from `languages::judge` under the configuration the run started with.
A file that states no picture is judged by its name for it, and is not read again (`a_file_that_states_no_picture_is_read_once`).
Files left unchecked for another reason are in the total only.
The files whose DD+ may be Atmos and those that may hide a commentary or their picture are counted apart from those due, while there are any, as in `322 still due and 40 to read again for Atmos, HDR or a commentary` (`a_file_that_may_hide_a_commentary_is_read_once_more`).
When files have given no answer for a week, the line ends with their number, as in `322 still due; 3 gave no answer for a week` (ruling 72 of the points plan, `the_run_says_how_many_files_gave_no_answer_for_a_week`).
A run that read nothing says it in a line of its own when it tried such a file again, which is once a day for each.

## A file that gives no answer

A file whose address does not resolve, whose read is cut short or whose tracks cannot be stored has been tried and not read.
It is asked for once in a run and counts as one of the thirty.
`Tries` counts such tries for each file (rule 6).
A file with fewer of them is read first, so one bad file does not hold up the rest, and after three a file waits a day between tries.
A run asks for at most `RETRIES_PER_RUN` (2) of the files that have waited so, and leaves the rest to the next runs (`a_run_asks_for_two_files_that_never_answer`).
That is one fewer than ends a run, so files that never answer cannot keep the others unread, however many they are.
The counts are kept in memory, and a restart forgets them.

A file that never answers stays due for good.
Until it is read no copy of its film or episode is replaced or deleted for its points, so one such copy beside a good one stops the film's upgrades.
The log line counts the files whose every try has given no answer for a week, those that wait for their next try among them.
It leaves out those due for their sound alone while the points of the sound make no difference, since no comparison waits for them then (`the_run_counts_a_silent_file_due_for_its_sound_alone_only_while_that_counts`).
It always leaves out those that may hide a commentary: a read for that which fails is tried again like any other, and the file keeps the reading it has (`a_read_for_a_commentary_that_fails_keeps_the_reading`).
The week starts with the first such try, and starts again after a read that found nothing to parse, or after a restart.
A file whose title TMDB has refused for that long is counted too, since nothing reads it either.

Three such files in a row end the run, because the service, or the way to it, is out then (`three_files_in_a_row_with_no_answer_end_the_run`).
A file that was read, or that could not be parsed, starts that count again (`an_answer_between_failures_lets_the_run_go_on_to_its_thirtieth_file`).
The three count as tries like any other.
Without that they would come first again in every later run, and three files that never answer would keep the rest of the library unread.
In a long outage each run moves three files behind those not tried yet, and in a small library a file may then wait up to a day after the service is back.

A 429, from the debrid service for the address or from its CDN for the file, ends the run (`a_busy_service_ends_the_run`, `a_busy_cdn_ends_the_run`).
The busy answer is no try, and no file waits a day for it.
It does put the file behind those not asked yet, because a 429 can be about one file, such as a limit on an address somebody is playing, and that file would otherwise come first in every run and end it (`a_file_that_is_always_busy_does_not_keep_the_others_unread`).
A busy answer costs the file one place in the order, as a try with no answer does, until the file is read (`a_busy_answer_moves_a_file_back_and_counts_for_nothing_else`).

The provider's cached address of a file is dropped only when the CDN refused it with a 403, 404 or 410 (`a_failed_read_is_a_try_and_only_a_refused_address_is_dropped`).
Players share that cache, and a timeout or a 5xx says nothing against the address.

## A file that cannot be parsed

A file in which the probe finds nothing to parse may have no tracks it can read, but one failed request inside the probe, or an error page sent with a 200, looks the same.
The run stores nothing for it at first, so the file stays due.
Once three runs in a row have found that, the third stores a reading with no tracks, and the file is not read again (`a_file_that_cannot_be_parsed_is_stored_with_no_tracks_after_three_runs`).
A file whose languages were read before keeps them, is counted by them in the log line, and its video and its sound are stored as unknown, or stay what an earlier read found (`a_file_that_no_longer_parses_keeps_its_languages`, `a_file_that_no_longer_parses_is_not_read_for_its_sound_for_ever`).
The single copy of a torrent DMM fetched goes on counting as the check of its fetch left it (`a_fetched_single_that_no_longer_parses_still_counts_as_its_fetch_left_it`).

Such a read is an answer, so it is none of the three tries after which a file waits a day.
The file keeps the place in the order it would have untried, and is read in each of the next runs whatever its earlier tries were (`a_file_whose_last_read_found_nothing_to_parse_keeps_its_place`).
A try with no answer in between starts the count of three again, and from then on the file's tries with no answer decide its place and its waits as before (`a_read_with_no_answer_starts_the_count_of_unparsed_reads_again`).
A busy answer changes neither count, but it moves such a file back like any other.
When the empty reading cannot be stored, that is a try with no answer (`an_unparsed_file_that_cannot_be_stored_is_a_try_with_no_answer`).

## The languages of the title

Under `AUDIO_LANGUAGE=original` a file is judged by its title's languages, so the run has them before it reads the file (rule 12).
When the file's record has never had them, it fetches them from TMDB with `upgrade::LanguageBackfill` and stores them in every record that holds the title.
It does so even when the record has the title's original language, because a fetch also accepts the other languages TMDB lists for it.
A run asks TMDB once for a title.

While TMDB cannot be reached, the title's files wait for a later run, with no try noted, and the run goes on with the titles whose languages are known.
A title TMDB refuses, such as an id it does not know, counts as a try of each of its files, so after three runs it is asked about once a day (`a_title_whose_languages_tmdb_cannot_give_waits`).
Neither counts as one of the thirty.

A file that has a reading is due for its picture alone and waits for none of this.
The single copy of a torrent DMM fetched, which is due for its picture too, has none yet and is judged for its languages once it is read, so its title's languages are fetched for it as well, and it stays a checked copy (ruling 42 of the points plan, `a_fetched_single_stays_checked_once_it_is_read`).
It waits while TMDB cannot be reached, but when TMDB refuses its title it is read all the same, with no try noted (`a_file_due_for_its_picture_alone_does_not_wait_for_its_title_s_languages`).
Otherwise a single of a title TMDB does not know would stay unread for ever, and hold back every comparison with it.
Under any other sound setting the title's languages play no part, and the run neither fetches nor waits for them.
