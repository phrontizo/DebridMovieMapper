# `language_check.rs`

The reading job: it reads the sound and subtitle tracks of the library's files that nobody has read, and stores them.
It adds, deletes and replaces nothing.
The rule numbers are those of the design `docs/superpowers/specs/2026-12-21-checking-unread-files-design.md`, and what the tracks mean is `languages.md`.

A fetch reads the one file it checks, so without this job nobody knows the languages of a torrent added by hand, or of the other files of a fetched pack.

## Which files are due

`due_files` is pure and gives the files to read, in the order to read them.
A file is due when all of these hold:

- `languages::files_to_read` names it (rule 1): it is an MKV or MP4 placed as a film or on an episode, in a `Verified` record that counts, and its torrent was added by hand or holds more than one such copy (`a_mirrored_mkv_is_due_and_a_fetched_single_is_not`, `every_file_of_a_fetched_pack_but_the_one_checked_is_due`).
- It has no reading (`Store::all_readings`).
  A reading that does not decode counts as none, so its file is read again (rule 11).
- Its title is not leaving, and its release's corrections row, if it has one, decodes (rule 3).
- Its torrent is one the library can serve (`tasks::serving_torrents`): listed as finished and not hidden by the instant repair.
- The torrent's file list has it at the path in the record (`a_file_the_listing_does_not_serve_is_not_due`).
- It is not waiting out a day after three tries (below).

A file that a correction places on a title becomes due the same way (rule 2, `a_file_a_correction_places_becomes_due`).

Files of torrents added by hand come first, then those of fetched ones, and within each the torrent that came to the library last (rule 5).
A torrent an account move wrote again keeps the time it first came (`TorrentRecord::in_library_since`).

## A run

The scheduler runs `run_once` every `RUN_EVERY` (15 minutes), and at once when the scan is nudged (`scheduler.md`).
A run asks the debrid service for at most `FILES_PER_RUN` (30) files, one after another (`a_run_reads_thirty_files_one_after_another`).
It holds `AppState::run_gate` for reading and ends at the next file while a switch to another debrid account waits (`a_waiting_move_ends_the_run_at_the_next_file`).

It does nothing before first-start setup is finished, or while no provider or no TMDB key is set.
It also does nothing when the records, the lists, the corrections or the file lists cannot be read, or on a listing that failed or is suspect (`tasks::listing_is_suspect`), and logs why at warn.
It works out what to read from the records first and lists the account only when there is something, so a library that is read costs the debrid service nothing (`nothing_due_asks_the_provider_nothing`).
A cached file list is used only while the listing still has its torrent id, because a file resolved by an old id gives no address.

`AcquisitionEngine::read_tracks` reads each file (`acquire.md`).
The probe fetches the bytes itself and not through WebDAV, so a read does not count as playback and holds back no upgrade, dedup or removal (`a_read_does_not_count_as_playback`).
The run does not wait for an idle library either, since it deletes nothing.

A run that read something logs one line at info, such as `languages: read 30 file(s): 4 with the wrong sound, 2 without the wanted subtitles; 322 still due`.
The counts come from `languages::judge` under the configuration the run started with.
Files left unchecked for another reason are in the first number only.

## A file that gives no answer

A file whose address does not resolve, whose read is cut short or whose tracks cannot be stored has been tried and not read.
It is asked for once in a run and counts as one of the thirty, so a service that refuses everything is asked for thirty files a run at most (`a_service_that_answers_nothing_is_asked_once_for_thirty_files`).
`Tries` counts such tries for each file (rule 6).
A file with fewer of them is read first, so one bad file does not hold up the rest, and after three a file waits a day between tries.
The counts are kept in memory, and a restart forgets them.

A service that answers that it is busy ends the run, and the file it was asked for gets no try noted, since the answer says nothing about the file (`a_busy_service_ends_the_run`).

## The languages of the title

Under `AUDIO_LANGUAGE=original` a file is judged by its title's languages, so the run has them before it reads the file (rule 12).
When the file's record has never had them, it fetches them from TMDB with `upgrade::LanguageBackfill` and stores them in every record that holds the title.
It does so even when the record has the title's original language, because a fetch also accepts the other languages TMDB lists for it.
A run asks TMDB once for a title.

While TMDB cannot be reached, the title's files wait for a later run, with no try noted, and the run goes on with the titles whose languages are known.
A title TMDB refuses, such as an id it does not know, counts as a try of each of its files, so after three runs it is asked about once a day (`a_title_whose_languages_tmdb_cannot_give_waits`).
Neither counts as one of the thirty.

Under any other sound setting the title's languages play no part, and the run neither fetches nor waits for them.
