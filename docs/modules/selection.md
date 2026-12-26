# `selection.rs`

**Serve the best copy already in the account.**
PURE `plan_selection_repoints(records, selection, present, prefs, decided)` + idle-gated executor `repoint_to_better_copies(store, read_activity, idle_window, hidden_ids, current_data, prefs)`, called by the scan loop after `dedup_owned`: a `selection` slot moves from the copy it serves (present, settled, owned) to another present `Verified` copy of the same title that supplies it, at a STRICTLY higher `points::rank` (best rank, then smallest hash).
Both planners read the torrents' records (`Store::all_torrents`) and take a title's copies from the files each record places on it.
A record that is only shown counts for nothing and gives no copy.
Nor does a record whose files are unread, since it has no file a slot could name, and a slot serving such a copy is left alone, as one serving an unsettled copy is.
A copy supplies an episode with each file its record places on that episode as the first one the file carries, if the listing shows that file (`vfs::emittable_video_files`).
A torrent that holds an episode in two files therefore gives two candidates, and a slot can move from one to the other (rulings 113 and 114 of the points plan, `two_files_of_an_episode_are_chosen_between_as_two_torrents_are`).
Such a move is one like any other: it waits for an idle library and for the day after a changed setting, and nothing is made of the points of either file until every file the torrent holds of the episode was read (`an_episode_a_pack_holds_twice_is_served_by_its_points_and_judged_by_that_file`, `the_file_of_a_doubled_episode_stays_while_no_slot_may_move`).
A file less than a quarter as large as another one its torrent holds of the episode is too small to serve it (`is_a_clip`, rulings 119 and 125 of the points plan).
Such a file is mostly a clip about the episode that carries its code, and by its points or its sound it could otherwise hide the episode (`a_clip_never_takes_the_place_of_its_episode`).
A smaller version left out by this rule leaves a larger one serving.
Every planner takes the torrent's files from `files_by_episode`, which asks `is_a_clip`, and that measures them as follows:

- The size compared is what a file holds of each episode it carries, so a file of five episodes makes no clip of the single episodes beside it (`a_file_of_five_episodes_makes_a_clip_of_no_single_one`, `a_clip_beside_a_double_episode_is_a_clip`).
- A size of 0 is one the debrid service does not know yet, and such a file is neither far smaller nor far larger than any (`an_episode_of_unknown_size_is_no_clip`).
- Only a file the listing still shows makes another one a clip, for the slots, dedup and the prune after a swap, which have the listing at hand (`a_file_no_longer_listed_makes_no_clip`).
  The upgrade pass and the pages go by the record.
- A file an admin keeps is spared, and so is one a person placed on the episode by a correction (`a_file_a_person_placed_on_the_episode_is_no_clip`).

Whether such a file still keeps its torrent from being deleted is another question, which dedup answers (`tasks.md`, ruling 126).
Nothing waits for a file too small to serve to be read.
Every slot that names one goes in one step to the file that serves its episode, whatever holds the slot (ruling 127, `the_slots_of_a_small_version_of_a_double_episode_leave_it_together`).
That includes a pick, and a torrent turned away for the episode where no other copy has it.
Two versions of a double episode (`S01E01E02`) in one torrent both start at the same episode, and either may take the slot of each episode from the other.
Every slot that names the one version and an episode the other carries too moves in one step, or none does (`FileChoice::moves_to`, `the_slots_of_a_double_episode_move_to_its_better_version_together`).
A file that starts at a later episode of the one the slots name is such a version too.
Of episodes 1 to 3 in one file, 2 and 3 move together to a better file of those two, and 1 stays (`episodes_go_together_to_a_better_file_that_starts_inside_the_one_they_play`).
None moves while the torrent is turned away for one of the episodes, since the tree would then show both versions; the one shown stays.
A slot that names another torrent plays no part, and one that another torrent's copy serves better goes there in the same step.
A slot that comes to a double file, from another torrent or from another file of its own, comes to the version its neighbour's slot names (`a_torrent_serves_a_double_episode_from_one_version`, `a_slot_comes_to_the_version_its_neighbour_names`).
`episode_file` says that a slot is about to move only where the repoint would move it, so a copy never counts as due for a move that does not come.
Between two files of one torrent only their own paths are asked whether they are a dub, as the release's name speaks for both.
A file whose name carries no episode code supplies the episode the record places it on, the one its name maps to (rule 12).
Such a file now supplies a created slot and takes a slot by rank like a coded file, where version 9 read episodes from file names alone and gave it neither.
Apart from two versions in one torrent, a multi-episode file is a repoint target for its later episodes only when the file a slot serves has the wrong sound (ruling Y of the unread-files plan): then the largest file of the copy that carries the episode after another, and does not have the wrong sound, is a candidate too (`a_file_of_two_episodes_takes_its_second_one_s_slot_off_the_wrong_sound`).
The VFS keeps such a file visible while any slot selects it, so it then shows the file beside the copy that serves the file's first episode, and that episode is listed twice.
In a torrent that holds two shows, the other show's file with the same episode code is no copy of the episode.
A copy supplies a film with the film's copy in its torrent (`TorrentRecord::film_copy`), if the listing shows that file, and the slot then names it.
It never names the torrent's largest file, which in a torrent of several titles can be another title's, and no other file of the torrent stands in while the listing does not show the copy.
So a film's slot moves onto a copy inside a set, and off one, like any other (rule 41 of `docs/superpowers/specs/2026-12-08-torrent-holds-files-design.md`).
A film's slot is ranked by the film's copy in the slot's torrent, which the VFS serves whatever file the slot names.
Both the served copy and each candidate are ranked by the file they serve, at the quality `served_quality` gives it: that file's own quality (rule 4: a film's copy's, never that of a set's largest file, and an episode's own file's, as dedup ranks both; a slot naming a file its record does not place on the show reads the copy's quality, `TorrentRecord::quality_of`), capped on each axis by the resolution and source tier the file's own name tags, else by the nearest directory that tags one (a repackaged pack may tag only its season folders; a directory's cam word is ignored, since in a folder it is likelier a title word such as `Body Cam/`, and so is a directory's bare `web` word when nothing else in its name is a release tag (no year/SxxEyy/Season anchor, resolution, codec or other source tag: `release::web_source_is_a_title_word`), as in `Web of Lies/`), while an axis tagged nowhere keeps the file's, and counted checked only for an MKV/MP4 file.
A standard-definition source tag (`sd_hints`, read per alphanumeric token, so `MyDVDCollection` tags nothing and an `HD` token before `DVD` makes it HD DVD) counts, in `served_quality` only, as at most 576p when the same name tags no resolution: DVD (`DVDRip`, `DVD-Rip`, `DVD`, `DVDR`, `DVD5`, `DVD9`, `DVDRemux`/`DVD.REMUX`), PDTV, SDTV, DSR/DSRip, TVRip, VHSRip, plus HDTV/HDTVRip and the XviD/DivX codecs (scene naming leaves the resolution off only an SD release).
DVD, PDTV, SDTV, DSR, TVRip and VHSRip, a DVD remux included, also count as the lowest source tier (0), while HDTV keeps its tier and XviD/DivX tag none.
So a scene `show.s05e01.dvdrip.xvid-grp.avi` or `show.s01e01.hdtv.xvid-lol.avi` in a pack recorded 1080p BluRay serves at 576p and never takes a better single's slot or makes it redundant in dedup.
`release::parse` still reads `DVDRip` as no source and no resolution, so acquisition ranking and recorded qualities are unchanged.
A file's recorded quality can be its whole release's: the files of the title DMM fetched a torrent for take the quality of the fetch, and the account mirror fills an axis a file's name leaves untagged from the torrent's name.
The cap holds back no resolution that the size of the file's image gives (`QualitySummary::image_resolution`), which counts before both.
It keeps any other file at what it shows, so a mixed-quality pack (1080p BluRay MKVs plus a 480p DVDRip `.avi`) never takes a slot with a worse file, whether the file's name or its season folder tags it, and a slot already on such a file moves to a better copy.
A copy tagged only with other audio languages never takes a slot: `release::wrong_audio_language` on its torrent name, file name and the directories above the file, under the acquisition prefs with `AUDIO_LANGUAGE` resolved from the title's recorded languages (the served copy's, else those of any record that holds the title).
The upgrade engine applies the same test before staging.
Under the default `AUDIO_LANGUAGE=original` it is inert for a title with no recorded language, while an explicit `AUDIO_LANGUAGE` applies it to every title, as in acquisition.
Besides this pass, slots are written only by `observe` and the upgrade engine.
A correction of what a copy is clears slots in the transaction that rewrites the record (`Store::apply_correction`, rule 15 of `docs/superpowers/specs/2026-12-13-re-match-design.md`, `correcting.md`).
It clears an episode's slot that names a file of its release no longer placed on the episode, even when another file of the release now is, and a film's slot that names its release once no file of the release is placed on the film.
This pass makes a film slot only on a copy that is to serve in place of the one shown (below), so another film whose slot a correction cleared has none until an upgrade or a fetch writes one, and the tree serves the copy that holds most of the film meanwhile; an episode gets a slot again here only when two or more present copies supply it, or one holds it in two files of one name.
`record_mirror_owned` never writes one, so before this pass a better pre-existing or re-added copy stayed hidden behind a worse engine copy's slot.
Mirror copies get slots from this repoint, from upgrade swaps that replace them, and from `plan_missing_episode_slots`: a show episode with no slot that two or more present `Verified` copies supply (each with a file placed on it as the file's first episode, which the listing shows) gets a slot on the best of them, by the same ranking and the same wrong-language filter.
The VFS shows one copy of a film without a slot, so a film gets one from `plan_missing_film_slots` only when another copy is to serve it: when a slot on the copy shown would move, or when another is kept (below).
The VFS serves a film with no slot from the torrent that holds the most bytes of it (`DebridVfs::build_placed`): a torrent that holds several titles counts with its copy of the film and a torrent of one title with its whole size, so a single copy larger than a set's copy is served over the set.
An episode that one torrent alone holds gets a slot too when the torrent holds it in two or more files the tree would show under one name (ruling 113 of the points plan, `vfs::share_a_name`).
That slot is made once all of them were read, on the best of them by the same order and then by size, and none is made that would hide a file the tree shows under another name (`no_slot_is_made_where_the_tree_shows_both_files`, `no_slot_hides_a_third_file_under_a_name_of_its_own`).
Once the episode has a slot it moves to the best file the torrent holds of it, whatever that is named.
A clip that shares the episode's name counts as one of these files here, so the episode gets a slot on its own file.
An episode that comes after another in each of its torrent's files, as the second one of two versions of a double episode whose first one another copy serves, gets its slot the same way.
A slot made while the tree served canonical names stays when an admin turns to the torrents' own names, so an episode held in two files then shows one, where a library that never used canonical names shows both.
Which names the tree serves is read from the store (`DecidedTables::names`), and while that cannot be read no such slot is made.
A chosen multi-episode file gets the slots of the later episodes it is placed on too (as `observe` slots every episode a file carries), and a show whose copies' episodes all have slots is skipped before its files are looked up.
Without it the VFS listed such an episode once per copy for good: on 2026-11-12, copies that a dedup bug had deleted were re-added by hand and adopted by the mirror with no slots, and two shows listed 28 episodes twice.
Nothing is deleted; a slot serving an absent/unsettled copy is left to the VFS fallback; repair-hidden torrents aren't candidates, and nor is a copy of a release whose corrections row does not decode, which the tree does not serve (ruling 10, `the_executor_never_repoints_onto_a_copy_whose_corrections_row_does_not_decode`); a pass that cannot read the corrections table at all moves and creates no slot that tick and logs at warn (`the_executor_moves_no_slot_while_the_corrections_table_cannot_be_read`); an empty listing plans nothing; each write is a compare-and-set (`Store::create_selection_if_absent`, `Store::repoint_selection_if`) so a concurrent upgrade swap, `observe` write or dedup clear wins.
What the repoint can serve from is said in one place, which a keep's slots (`languages::slots_to_take`) ask too: `servable_torrents` keeps the listed torrents that are not hidden by repair and not of a release whose corrections row does not decode, and `gives_servable_copies` asks that a record be `Verified` with its files read.
What an admin decided comes before rank (rules 18, 25 and 29 of the releases design).
The planners take a `Decided`: the turned-away releases, the live pick marks by slot, the hashes of the open picks, and what the languages of each file count as (`languages::Judged`, which holds the files an admin keeps).
The executor reads them once per tick through `DecidedTables::read`, which judges the records it is given, and dedup reads them the same way.
A slot whose live mark names the copy it serves is not moved, however much better another copy is (`a_picked_slot_is_never_moved`, `the_executor_keeps_a_picked_slot`), except onto a file kept for the slot, or when the picked file has the wrong sound (below).
A pick names a release and not one of its files, so within the picked release the slot moves to a better file as it would without the pick (ruling 123 of the points plan, `two_files_of_an_episode_are_chosen_between_as_two_torrents_are`).
The mark stays, since it names the hash.
The executor writes each repoint with `Store::repoint_selections_unless_picked`, those that leave one file for another of its torrent in one transaction, so a pick swapped in on the very copy a repoint was planned from, after the tick read the marks, still holds its slot; a pick the plan saw on a copy turned away for the slot is named as one the write may replace (`a_repoint_planned_before_a_pick_leaves_the_slot_to_it`).
The planner checks that the mark names the slot's own hash, so a mark left on another hash holds nothing (`a_slot_whose_mark_is_dead_moves_as_today`).
A copy turned away for a slot ranks below every other copy of it.
No slot moves onto such a copy and none is made on one, and a copy turned away for one episode is still a copy of the others (`no_slot_moves_onto_a_turned_away_copy`).
A slot such a copy serves moves to the best other copy, a worse one too, one slot at a time as replacements arrive; only the audio-language filter still applies (`a_slot_served_by_a_turned_away_copy_moves_to_any_other_copy`).
A slot only turned-away copies can serve stays where it is (`a_slot_a_turned_away_copy_alone_can_serve_stays`).
A mark on a copy turned away for its slot holds nothing, so the slot moves as for any turned-away copy.
The copy of an open pick (decision 20 of the releases plan) takes no slot, and a slot it already serves stays, until the pick job swaps it in (`an_open_pick_s_copy_is_left_to_the_pick_job`).
When the turned-away releases, the marks, the pick requests, the decisions to keep a file or the readings cannot be read, the executor moves and creates no slot that tick and logs at warn (decision 11, `the_executor_moves_no_slot_while_a_decided_table_cannot_be_read`, `keeps_that_cannot_be_read_move_nothing`).
A single reading that does not decode makes its file count as unread until the reading job has read it again (`a_reading_that_cannot_be_read_moves_no_slot`).
The languages of the two files come next, before quality (`languages::takes_slot`, rules 16 to 23 and 34 of `docs/superpowers/specs/2026-12-21-checking-unread-files-design.md`).
A slot whose file has the wrong sound moves to any copy that has not, a worse one too (`a_1080p_russian_copy_gives_its_slot_to_a_720p_english_one`, `an_unchecked_copy_takes_the_slot_of_a_wrong_sound_one`).
No slot moves onto a file with the wrong sound, unless it leaves a turned-away copy and no other can serve it (`only_a_wrong_sound_and_a_turned_away_copy_the_wrong_sound_one_serves`).
A file nobody has read takes no slot from a checked one, and gives way to any checked candidate for the same slot (`an_unread_1080p_pack_takes_no_slot_from_a_checked_720p_copy`).
A file kept for a slot takes it from any other copy, a picked one too, and keeps it (`a_kept_file_takes_its_slot_back_and_leaves_it_for_nothing`).
Its name does not stop it, but a kept file turned away for the slot takes nothing.
The audio-language test above goes by names, so it is not asked of a file whose tracks state a wanted language (`tracks_that_state_the_language_outweigh_a_name_that_says_rus`).
A pick whose file has the wrong sound holds no slot: `DecidedTables::read` leaves its mark out of `picks` and notes the slot in `void_picks`, which lets the repoint write over the stored mark (rule 22, `a_pick_does_not_hold_a_slot_with_the_wrong_sound`).
`plan_missing_episode_slots` gives a file with the wrong sound a slot only when no other copy qualifies, and leaves the later episodes of such a file to any copy that has them with other sound (`a_wrong_sound_file_gets_a_missing_episode_slot_only_when_no_other_supplies_it`).
When a file of an episode has the wrong sound and no file that carries it first may serve without, the largest file of another copy that carries it after another episode and does not have the wrong sound gets the slot, one copy supplying the episode first being enough; that file takes no further slots for its other episodes (ruling Y, `a_file_of_two_episodes_gets_its_second_one_s_missing_slot_off_the_wrong_sound`).
`plan_slots` gives what the executor plans, and `episodes_given_the_right_sound` the episodes of a show whose slot it moves onto, or makes on, a file without the wrong sound, which the upgrade pass then searches for no replacement (`upgrade.md`).
`plan_missing_film_slots` looks at a film with no slot, and at the copy the VFS shows for it.
When an admin turned that copy away for the film, the best of the others gets the slot, whatever its points and its sound (ruling 45 of the points plan, `a_film_with_no_slot_gets_one_off_its_largest_copy_when_that_was_turned_away`).
When that copy has the wrong sound it gives the slot to the best copy that has not, and when another copy is kept it gives the slot to that one (rule 23, `a_film_with_no_slot_gets_one_when_its_largest_copy_has_the_wrong_sound`, `a_film_with_no_slot_gets_none_when_the_largest_is_fine`, `a_film_with_no_slot_gets_one_on_its_kept_copy`).
Otherwise the points decide as they do for a slot: the best copy that `points::takes_slot` prefers to the one shown gets the slot, and with none the film stays without one (ruling 39 of the points plan, `a_film_with_no_slot_gets_one_on_the_copy_with_more_points`).
So a film served from its largest copy moves to a smaller one with more points, and off a copy of a ruled-out kind (`a_ruled_out_copy_serves_only_when_no_other_can`), and the next repoint leaves the new slot where it is.
It takes only a copy the repoint may move a slot onto (`Candidate::may_serve`).
A copy of a resolution on "Never" gets no slot beside an allowed copy and gives its own up to one, and an allowed 2160p copy does both by its points (rules 22 and 26 of the points design, `a_film_with_no_slot_gets_one_on_no_copy_of_a_resolution_on_never`, `a_2160p_copy_takes_and_gives_a_slot_by_its_points_unless_2160p_is_on_never`).
For a day after a language setting or the points changed (`DecidedTables::settling`) the executor moves no slot and makes none for a film, so a mistaken setting can be put back (rule 14, `no_slot_moves_for_a_day_after_a_language_setting_changed`; rule 27 of the points design, `for_a_day_after_the_points_changed_nothing_moves_and_nothing_goes`).
After a change of language a pick's mark also holds for that day whatever its file's sound; a change of the points leaves a mark on a file with the wrong sound void (`a_change_of_the_points_is_no_change_of_a_language`).
It still gives an episode that several copies hold its missing slot meanwhile, but not one that a single torrent holds twice, which the tree shows once already.
Where the languages, a pick and a turned-away copy decide nothing, the points do, once both files were read for their picture, and for their sound while that can make a difference (rules 19, 20 and 40 of the points design, `a_slot_moves_for_the_sound_that_was_read`).
Until then the slot stays, and so it does between two copies of equal rank.
An `Upgrade` always ranks above the copy it replaced, so the repoint never moves its slot back (`points.md`).
A pack that gathers a season may rank lower than a single by less than the step, and there consolidation leaves the slot of an episode whose better copy stays in the account, so the repoint has nothing to move back (ruling 38 of the points plan, `upgrade.md`).
One exception keeps the repoint from undoing the upgrade engine: a slot serving a checked copy moves onto an unchecked one only when the unchecked one's resolution has more points or the checked one alone is of a ruled-out kind.
Every repoint raises the slot's per-file rank, or moves it off a copy turned away for it, off the wrong sound or onto a kept file, and none goes back, so it converges.
A slot served by a turned-away copy moves onto an unchecked copy at any resolution.
A slot whose title has no other copy is skipped before any file lookup, unless its torrent holds the episode in several files.
Every other candidate file is ranked by what its path shows, however low its recorded quality ranks: `served_quality` never gives a higher resolution or source than it is given, but an admin can have given the lower one more points (`a_file_that_shows_less_than_its_pack_takes_a_slot_when_the_points_say_so`).
A candidate's files are indexed once per plan, on its first lookup (`FileIndex`: a film's copy, or a show's files per first placed episode and its largest per later one, among the files the listing shows), so a pack offered for many slots is not looked through again for each one.
The ranks are compared by `points::takes_slot` (`points.md`), which holds the exception above.
No slot moves onto a copy whose files the debrid service has lost, and one that names such a copy stays where it is, so a pick keeps its mark and the slot's own choice serves again when the files come back.
Meanwhile `stand_in_for_lost` gives the tree's build another copy for the slot, and writes nothing: the one `plan_missing_film_slots` or `plan_missing_episode_slots` would give the film or episode a slot on among the whole torrents (`the_best_whole_copy_stands_in_for_a_lost_one_and_its_slot_stays`).
It waits neither for an idle library nor for the day after a changed setting, since only what the tree shows changes.
Where the planners give none, as with one whole copy, or with none that may take a slot, the tree itself shows a whole copy before the lost one (`vfs.md`).
`CopyOrder` puts the copies of a title in order for the pages, and moves nothing: the card names the first one's quality and the title's page lists them all (`ui.md`).
A film's first copy is the one the library plays: the one its slot names, or, with no slot or a slot on a torrent no longer there or that does not hold the film any more, the largest one, as the VFS chooses it.
It is told from the torrents the tree serves (`servable_torrents`), so a copy the instant repair hides, or whose corrections row does not decode, is never named as the one that plays (`a_card_names_no_copy_the_repair_hides`).
A torrent that is only shown can be the largest one: no page lists it as a copy, and then none of the listed ones counts as played (`a_card_names_the_copy_the_library_plays`).
So the page and the player agree while a slot waits, as in the day after a change of the points.
After it a copy's place is a key of these parts, in this order, so the order is total (`CopyPlace`):

- The copy can serve a slot (`servable_copies`). One the instant repair hides, one whose corrections row does not decode and one still being checked cannot, so they are listed last.
- It was not turned away. A show's copy counts as turned away only when each of its episodes is.
- It may take a slot (`Candidate::may_serve`), so a dub by its name comes after a copy that is none, one with the wrong sound included, as a slot has it. This is asked only of a copy that can serve.
- What its languages count as: a kept file first and the wrong sound last.
- It does not give way to copies that passed (`CopyOrder::gives_way`).
- The `points::rank` of its file as judged and as served.

A show's copy is placed by its largest episode file in all of these but two: whether it was turned away and whether it gives way are asked of each episode.
A copy gives way when, for more than half of the episodes it could serve, its own file is still due to be read for its languages and another copy that may take the slot has one that passed, which is when `best_of` passes the first one over.
So a season 1 copy that passed does not put an unread season 2 copy behind it, and one episode that passed does not put the unread pack of its season behind it.
Those cases are in `a_shows_copies_stand_in_the_order_its_episodes_are_served`, and `the_copies_stand_in_the_order_dmm_ranks_them` checks that the first line is the copy `plan_missing_episode_slots` gives the slot.
Only the torrents that hold a title another one holds too are read for it, and a read that fails leaves out what it would have said and no more: with the readings unreadable a copy turned away still comes last.
Of two copies equal in all of that the first is the one of the earlier episode, and then the one of the smaller hash, on the card as on the page (`a_card_names_the_copy_its_page_lists_first_where_two_are_equal`).

`episode_file` says which file a torrent serves an episode from, and every planner asks it (ruling 114 of the points plan): the slots, dedup, the upgrade pass and the screen that confirms a change of the points.
So none judges a torrent by another file than the one its slot names or would name.
`files_a_slot_can_name` gives every file it chooses from, each with whether it is still to be read, for that screen's count of unread files.

- It is the file the slot names, when the slot names this torrent and a file placed on the episode.
- Otherwise it is the file a slot would be given among those that carry the episode first, or among all when none does: a kept file, else one that is no dub by its path, then by the class of its languages, its `points::rank` and its size (`one_function_says_which_file_a_torrent_serves_an_episode_from`).
- While one of those files is still due to be read, for its languages, its picture or a sound that counts, it is the largest, and the copy counts as due.
  With a slot the file stays the slot's, and the copy counts as due as well.
- With no slot of its own on the torrent, an episode of a double file is served by the version its neighbour's slot names.
- A copy also counts as due while its slot names a file that the next repoint moves it off, to another of the same torrent.
  It does not where an admin turned the torrent away for the episode, or a slot that would have to move with it may not.

`DecidedTables::read` tells the standings which file each slot names (`Judged::with_slots`), so a planner needs no second read for it, and `know_slots` says it anew for a library a swap is about to leave.
`served_quality` and `takes_slot_from` are `pub(crate)`: dedup and the upgrade engine use `served_quality`, and `observe`'s pack gate `takes_slot_from`, which asks the repoint's own question of the two files, so the repoint never moves back a slot `observe` wrote.
So is `episode_slot_quality`, the quality an episode slot's file is ranked at (its own, else the copy's when the record does not place it on the show), which the repoint reads for the file a slot serves and `observe`'s pack gate for the slot's holder, so the two cannot read that side differently.
So are `title_language_requests`, `title_audio_prefs` and `copy_tags_wrong_audio`, which dedup shares for its audio-language test.
