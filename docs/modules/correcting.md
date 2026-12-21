# `correcting.rs`

What a person's correction of a copy changes, and the one write that makes it.
The rule numbers are those of the design `docs/superpowers/specs/2026-12-13-re-match-design.md`; decisions and rulings are those of its plan, `docs/superpowers/plans/2026-12-13-re-match.md`.
A correction is kept in the store's `corrections` table (`corrections.md`).

## Asking

A `Subject` says what is corrected: one file of a copy (`File`, by the release's hash and the file's path as the record holds it), every file of a copy shown as a title or beside it (`Title`), a title on the user's own list that they started, or one episode of it (`Mine`), or the removal of a file's correction (`Undo`).
A `Target` says what it is: a film, a show, episodes `first` to `last` of one season of a show, or nothing.
Only an admin names a copy's file, a title of a copy or a correction to remove (rule 28); a member who asks for `File`, `Title` or `Undo` is refused with `Refused::NotAllowed`.
Any user, an admin too, may ask for `Mine`: a title on their own list that they have a stored play of, as the film, one episode they started, or the whole show (rule 29).

## A user's own correction

`may_correct(store, user, title)` says what `user` may correct of `title`.
It answers nothing when the title is not on their list or they have no stored play of it, and otherwise each film or episode they have a play of as `(season, episode)`, in order.
For a film it answers `MOVIE_ITEM` alone, and nothing when the film's watch state holds no play of `MOVIE_ITEM`.
The pages draw their links and their screen of started episodes from it.
It reads the lists whole (`Store::list_snapshot`) and then, only for a title on the user's list, the user's watch state of the title (`Store::try_get_watch`), so a title that is not on the list answers nothing whatever its watch state holds.
A read that fails is an error for the page to show, never an empty answer.

A `Mine` is checked before anything else is read, and refused with `NotAllowed` when `may_correct` answers nothing, when a film is asked for with an episode, or when the episode asked for is not one they have a play of; `Unreadable` when `may_correct` fails.
It is then turned into the subjects an admin would give for the same copies and files (rule 30), and nothing else:

- for a film, `Title` of the film on the copy the library serves it from;
- for one episode, `File` of the file the library serves the episode from;
- for a whole show, `Title` of the show on each copy that serves an episode they have a play of, each copy once, so a copy of a season they have seen nothing of is not touched.

The film or the one episode that the library serves from no copy is refused with `NoSuchCopy` (ruling 18).
So is the film or the one episode it serves from more than one file, of one copy or of two, such as two versions of an episode under different original names, since DMM cannot tell which one the member watched (ruling 19); an admin corrects it from the copy's page.
Of a whole show, each copy that serves an episode they have a play of is taken, every one of them where the library serves an episode from more than one.
An episode the library serves from no copy is left out, and the show is `NoSuchCopy` only when the library serves none of the episodes they have a play of.
`Unreadable` when the records cannot be read, and in place of `NoSuchCopy` when a release that holds the title has a corrections row that does not decode, or the corrections cannot be read, since the tree serves nothing from such a release and an admin cannot correct it from the copy's page either (`served_by_none`).
`names_a_copy` runs these checks alone, with no TMDB, so a member's first screen can say the refusal before the search (`ui.md`).
Those subjects are planned as an admin's are, with every refusal below, so a member's correction has an admin's effect on the copies it names.
A refusal of any one copy refuses the whole plan, so one copy of a whole show that is still being checked or whose files are unread refuses the whole show's correction.
A copy whose corrections row does not decode refuses it too, which can happen only while the tree is older than the row, since the tree serves nothing from such a release (ruling 9).
A member therefore reaches no copy of a title that is not on their list, no copy that serves nothing they have a play of, and no copy at all through `File`, `Title` or `Undo`.

The copy the library serves an item from is the one the served tree serves it from (rule 30, ruling 18), read from the tree the last scan built (`AppState::vfs`) and not chosen again beside it.
Only the title's own folder is read (ruling 19): the folder under `Movies/` for a film, or `Shows/` for a show, whose name ends in `[tmdbid-<id>]`, with the ` (n)` suffix the tree adds when another folder took the name first.
A tree older than the last correction therefore offers no file that was since moved onto the title from another folder.
The folder is read once for all the items asked, and each media file in it names its torrent's hash and its path in the listing.
Its record's file is found by pairing the record's files with that listed file (`torrents::pair_with_listing`, ruling 4), and the copy serves each item of the title that file is placed on.
So a slot on a release the debrid service does not list decides nothing, and a release whose corrections row does not decode serves nothing (ruling 9).
A shown copy whose record's files are unread serves each item its record holds, beside any read copy that serves it.
When a read copy serves the same film or episode, a correction of that one item is `NoSuchCopy`, and a whole show's correction takes the unread copy, which the plan refuses as not read yet.

## Planning

`plan(app, by, subject, target, now, tmdb_wait)` gives a `Plan` and writes nothing.
A `Mine` is first checked and turned into an admin's subjects (above); every other subject is planned as it is.
For each copy it reads the record, the release's corrections (`Store::corrections_of`), the release's cached listing when that lists every file of the record as the record holds it (else the record's own files stand for it), and the selection slots, and TMDB is asked once for all of them.
A refusal of any one copy refuses the whole plan.
It refuses, with nothing changed:

- `NoSuchCopy` for a release with no record, a path the record does not hold, a title none of its files is shown as or beside, and a file DMM does not treat as a video (`vfs::is_video_file` is false, as for a sample or an extra; ruling 11), since neither placing nor the engines place such a file;
- `StillChecking` for a `Pending` copy that is not a lapsed copy added back (`re_added`), and `NotReadYet` for a copy whose files are unread (rule 18); an undo is refused the same way;
- `Unreadable` for a record that cannot be read or does not decode (`Store::try_get_torrent`), for a release whose corrections row does not decode, so no correction is made or removed on it, and when the selection cannot be read (`Store::try_all_selection`), since a plan made without it would leave slots naming a moved file;
  also when the records, the lists (`Store::list_snapshot`), the watch state (`Store::try_all_watch`), the users, the designated user (`Store::try_ui_setting`), the time setup finished (`Store::try_setup_finished_at`) or the settings record cannot be read, since a plan made without one of them would move plays and drop entries against nothing;
- `TmdbUnavailable` when TMDB does not answer within `tmdb_wait`, or answers an error, for the title or for the season (rule 5);
- `NoSuchEpisode` for a season TMDB refuses (a 404) or an episode in the range it does not list, a range whose first episode is after its last included (rule 10);
- `NothingToChange` for a change that shows every file as it is shown now, such as the same correction again, a file set to the film it is shown as or a whole title set to itself, though its row would say it (ruling 21), so an admin's page and a member's give the same answer, and for an undo of a file with no correction.

The target's title is read from TMDB with its name, year, original and spoken languages, and IMDB id, which is empty when TMDB knows none (rule 4, decision 18).
A file corrected to a film is placed as the film, and to episodes on those episodes, season 0 included.
A file corrected to a show is placed as `schema_v10::show_placements` places it, by the episode codes of its name.
When the show has a translation in force (`Store::numberings`, read once per change), the names are read in it as the scan reads them (rule 8 of the episode numbering design): the moving files together with the record's uncorrected video files on or beside the show, for the episode the copy was fetched for when it names the show (`a_show_becomes_a_show_with_a_translation_read_in_it`, `a_file_becomes_a_file_of_a_show_with_a_translation_read_in_it`).
Each such correction keeps how its file's name was read (`Correction::numbering`), so the tree serves a translated file under its TMDB episode and does not serve one TMDB has no episode for.
A file a person gives a film, episodes or nothing is read as named.
A file corrected to nothing is placed on nothing beside no title (rule 11); the tree still shows it beside the largest title its copy holds.
A correction to a whole title moves every video file shown as the title or beside it (rule 9): to a film, the largest is the film's copy and the others sit beside it (`schema_v10::film_placements`); to a show, each file is placed by `show_placements` over the listing, so a file with no code is placed as that function places one; to episodes, the largest carries them and the others sit beside the show; to nothing, every file is placed on nothing.
The files of the copy's other titles stay as they are.

Each moved file gets one `Correction`, of scope `File` or `Title`, by the user's id and name at `now`, holding the title it is placed on or beside.
A file with no correction yet keeps in it what DMM showed it as (`was`, `was_title`) and how the copy had arrived (`origin`, `fetched_for`).
A file corrected again keeps those of its first correction (decision 4), and so does a new correction on a release a correction already made added directly.
Every file of the record is paired with the row's corrections at once (`corrections::by_listed_path` over the record's files, ruling 4), not file by file.

An undo (rule 13) takes the file's correction off the row, and with it, for a correction of scope `Title`, every correction of that act: scope `Title`, the same user and the same time (decision 3).
Each of their files is placed as its correction's `was`, and `was_title` comes back among the titles.
Files put back on or beside a show are read again together as that show's files, since their `was` does not say how their names were read and the show's numbering may have changed since (`an_undo_reads_the_files_put_back_on_a_show_in_its_translation`).
A show numbered alike is read too, so a file placed by a translation the show no longer has comes back as named (`an_undo_reads_the_files_put_back_on_a_show_numbered_alike_since_as_named`).
The row is removed with its last correction.

The record afterwards is the record with those placements.
It keeps `added_at` and `first_written`, since the copy is the same copy in the library, so its stay in the library does not start again.
Its titles are those its files are placed on or beside, taken as `placing::place_torrent` takes them: first the titles the row's corrections store, in the order of the files, then those an undo brings back, then the record's own (`placing::titles_placed_on`).
So the record a correction writes and the record placing gives from the same row agree on the corrected files and the titles.
A copy DMM fetched that no longer holds what it was fetched for becomes one added directly, with no `fetched_for` (rule 17).
What it holds is the film's copy for a fetch of a film and the episode for a fetch of one episode.
A copy fetched for a whole season, or for a whole show, holds it while any one episode of that season or show is placed on a file, and becomes added directly only when none is (ruling 13).
Only a file placed on the film or on an episode holds what the copy was fetched for, so a show copy left with only extras beside the show, or a film copy left with only a file beside the film, becomes added directly.
One that still holds it stays fetched.
One that held nothing it was fetched for before the correction either, such as a show's copy whose every file was beside the show, also becomes added directly once a correction moves its files.
An undo that leaves the release no correction puts the copy back as DMM read it before the first correction, how it arrived included (rule 13), so such a copy is fetched for the show again and is not protected as one added directly with files DMM could not place (`a_fetched_copy_whose_files_were_all_beside_its_show_becomes_added_directly`).
A partial undo, which leaves corrections in the row, follows what the copy holds, as a correction does.
A copy a correction made added directly, whose row says DMM had fetched it, is fetched again with its `fetched_for` once it holds that again, whether by an undo or by a later correction (ruling 14).
That holds for a record the account mirror adopted again, as added directly, after DMM forgot it: the corrections row outlives the record and is what remembers that DMM fetched the release.

The plan clears the selection slots that name the release and no longer serve what they are for (rule 15, ruling 12).
An episode's slot is cleared when the file it names is not placed on the episode afterwards, even when another file of the release now is, because the tree checks an episode's slot by its file: two episodes of one pack swapped by two corrections would otherwise leave the slot of one on the other's file, and the tree would hide it.
A film's slot is cleared only when no file of the release is placed on the film afterwards, and a file shown beside the film does not count.
While one is, the slot stays as it is, path included, because the tree serves a film by the release its slot names.
Nothing creates a film slot again before an upgrade or a fetch writes one, and until then the tree serves the copy that holds most of the film, so clearing a slot the release still serves would drop the choice of copy for a film with several.
An episode whose slot is cleared gets one again from the selection pass only when two or more present copies supply it (`selection.md`); until then the tree shows it by its fallback.
The store clears a slot only while it still holds the entry the plan read, the same release and the same file.

A `Plan` holds one `CopyChange` per copy (its hash, the record and the row it was drawn from, the record and the row afterwards, and the slots to clear), the play moves, the list changes and the titles to fetch again (below), the titles the files were shown as (`from`), the title they are corrected to (`to`, none for nothing) and the time.
`Plan::fingerprint` is a hash of the plan as JSON, as 16 hex digits, made with the hasher the Settings page uses (decision 17).
It leaves out the times the plan sets to when it was made, by their fields: the plan's own `at`, the `at` of each correction it makes (one not in the row it was drawn from), that of each play move, and the `added_at` of each entry the plan makes.
The plan keeps the indexes of the entries it makes, so an entry put back as it was keeps its own `added_at` in the hash, even when that is the plan's second.
Every other time counts, a record's `added_at` included, even when it is the same second.
A plan made again later for the same change has the same fingerprint; one drawn from another record, another row or another answer from TMDB has another.
A plan that does not encode has the empty string for a fingerprint, which matches no confirming screen.

## What follows for the plays

Call the title a file was shown as A and the title it is corrected to B; for an undo, the correction's title is A and the file goes back to B, and everything below runs the same way.
The plan reads every record, the lists, every user's watch state, the users and the settings record, each whole or the plan is refused.
It judges each record as the correction leaves it.

Each file whose placement changes takes the items it was a copy of to the items it is a copy of now (`paired`).
An item in both stays where it is.
Each other item goes to the item of the same season and episode, so a show corrected as a whole moves episode 1x2 to B's 1x2.
The rest pair off in order, so a film corrected to an episode moves the film's item to that episode.
An item left with nowhere to go does not move, as for a file corrected to nothing or set beside a title.

A user's play of such an item moves when all three conditions of rule 25 hold:

- no record that counts holds that film or episode once the correction is made, whatever its status and whether or not it is in the account (decision 12), so the corrected file was its only copy;
- the play has a date, and that date is no older than the release's stay in the library (`TorrentRecord::in_library_since`);
- the user has no later play of the item it goes to.

The play moves with its played mark, position and time, and the item it left keeps a cut-off at the plan's time (rule 26, `Store::move_plays`).
When two of one user's plays would go to the same item, as when a whole show is corrected and two files land on one episode of B, the later play moves and the other stays where it was; of two plays of the same time, the first in the record's file order moves.
A move is to be written to Jellyfin when its user is linked to it (`PlayMove::linked`, rule 27, decision 10), also before the settings record names a server, and is never written for a user who is not linked.
`PlayMove::server` names the server when the settings record names one, and the row the play arrives in is then reckoned against it; a row with none is reckoned at the user's next reading.

## What follows for the lists

None of this is planned until first-start setup is finished.

Here a record holds A when one of its files is placed on A's film or on an episode of A (ruling 15); a file shown beside A does not count.
While a record's files are unread nothing is placed yet, so it holds a film it names among its titles, and a show whose episodes it lists when the show is its only title (`TorrentRecord::episodes_of`).
A record holds A as its own when it holds A and was added directly or fetched for A (`keeping::own_titles`, ruling 16).
Such a record keeps A waiting for the designated user's list by itself.

For each title A a moved file was shown as or beside (rule 23):

- a `DirectAdd` entry is dropped (`ListChange::Drop`, no record of its leaving) once no record that counts holds A as its own;
- a `StartedWatching` entry is dropped once every play its user had of A moved;
- an entry a person made (`Ui`, `Setup`) stays;
- a user whose entry for A came off as finished, and whose play that finished it moved (watched to the end, dated no later than the entry left), gets A back as its entry was, from the `list_left` row (decision 11).
  A row whose entry is `DirectAdd` puts it back only while a record that counts holds A as its own, since otherwise the same plan would drop it.
  A row from before entries were kept with it puts back an entry made in the UI, except for the designated user when the copy had been added directly before any correction.

A title whose last entry a drop takes starts its removal delay, as any title that goes off its last list does.

For each title B a user's plays moved to (rule 24, decision 13), a user who does not list B gets it as a `StartedWatching` entry made at the plan's time, a show always and a film unless the moved play finished it.
A user whose `list_left` row for B is no older than the latest play that moved there gets none, as the list rules give none to a user who left a title after their last play of it.
The entry is written by the correction, since `watchlist::plan_list_changes` adds none for a play older than the user's `tracking_since`.
B on no list after that waits for the designated user's list, as a title added directly does (`keeping::waiting_for_the_designated_user`).

The list changes are in the order of their user and title, one per user and title.
`Plan::refetch` holds each title A that a list still holds once the changes are made and that no record that counts holds (rule 22).
It also holds a listed show when an episode of it the corrected copy supplied is left with no record that counts holding it, though other records hold other episodes (ruling 17), so that episode is looked for at once and not at the next episode check.

## Making

`apply(app, by, subject, target, drawn, now, tmdb_wait)` holds `AppState::jellyfin_gate` for reading from its plan to its last Jellyfin call, so the server the plan read from the settings record is the one it writes to.
It plans again at `now` and refuses with `Changed` when the plan's fingerprint is not `drawn`, the one the confirming screen was drawn with (rule 38).
When the plan made again does not encode, it refuses with `Unsaved` and logs the release's first eight characters at warn.
It then writes the plan with `Store::apply_correction` in one transaction, the records, rows, slots, list changes and play moves together, with the note of a search for a replacement taken off each file placed on another title or episode, which refuses with nothing written when a record or a corrections row is no longer the one the plan was drawn from, or while a removal is deleting one of the releases (`Store::claim_for_removal`), both as `Changed`; a write the store fails is `Unsaved`.
The write waits for the user changes' lock (`users::user_changes_guard`).
A reading of Jellyfin holds that lock from its reading of the store to its write (`jellyfin_sync`), so a reading under way cannot store the old item's play again after the correction moved it: the correction writes before the reading reads the store or after it has written.
Under the lock a user's own correction is refused with `NotAllowed` when its title has left their list or the play it was allowed by is gone, since the list page takes the same lock to remove a title.
Under the lock it then reads the library again and draws the plays, the list changes and the titles to fetch again anew for the same copies; when they differ from the plan's, it refuses with `Changed` and writes nothing.
A play stored, or a list changed, between the plan and the write is so never overwritten by a plan drawn before it.
The plan itself is not drawn under the lock, since it waits for TMDB, and a reading of Jellyfin would wait behind that.
A correction made is logged at info with the user's name, the release's first eight characters, and the titles before and after, named with their years; an undo is logged as the removal of a correction (rule 40).
No path is logged.

Then, holding no lock but the gate, it clears the old marks on Jellyfin (rule 27, decision 10).
For each user linked to Jellyfin whose play moved, it reads the user's items once (`JellyfinClient::user_items`) and sends `DELETE /UserPlayedItems/{itemId}?userId={userId}` (`JellyfinClient::clear_played`) for each item Jellyfin reports played or started whose every film or episode (`jellyfin_sync::titles_of_item`) is one whose play moved.
An item that also stands for an episode whose play stayed, such as a file of two episodes of which only one episode's play moved, is left alone.
All of these calls together get ten seconds.
A call that fails, or a Jellyfin that does not answer in time, is logged at warn with no address or key and changes nothing else: the correction is already written, and the cut-off keeps the old mark from counting (rule 26).
The moved play reaches the new item at the next full reading, which writes it once Jellyfin has the item (`jellyfin_move::write_outstanding`); until then the new item's unplayed report does not clear it.

When `Plan::refetch` holds a title, it wakes the reconcile and episode jobs (`AppState::reconcile_nudge`), as a press of "Add" does (rule 22).
It leaves the title's fetch misses as they were, so the title is fetched under the usual pacing (decision 14).
Last it wakes the scan (`AppState::scan_nudge`), so the tree and Jellyfin follow at once (rule 8), after the old item's mark was cleared while Jellyfin still had the item.
Once written, the copy counts as a copy of what it now is, for dedup, upgrades, the list rule and an account move (rule 19), as `tasks::try_group_owned_by_tmdb` and `keeping::is_unsplit_set` read the record.
