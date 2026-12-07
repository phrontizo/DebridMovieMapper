# `fetch_pacing.rs`

Pacing for searches, so that one new title or a large setup cannot make the service search for thousands of episodes in one run.
`FetchMiss` holds how many times fetching a slot failed and when it last did.
With `no_imdb_id` unset it is a miss: each of those tries was a search that found nothing.
With `no_imdb_id` set it is a mark: each try found that the title has no IMDB id, neither stored nor at TMDB, so no search could start.
A slot is the string from `store::movie_slot` or `store::episode_slot`.
`Store` keeps one record per slot (see `store.md`), as JSON.
A record written before the mark existed has no `no_imdb_id` field and reads as a miss, and a miss is written without the field, as it was then, so no schema version changed.
`FetchMiss::after` gives the record after one more failed try: the count goes on when the try failed as the last one did, and starts again at one when it did not, so a search that replaces a mark counts as a first miss and the other way round.
For a miss, the last one is the slot's own record.
For a mark it is the highest-counted mark of the slot's title, on whichever of its slots, since the IMDB id is the title's: a show whose marked episode left what is wanted still waits a week after a second mark on another episode, and not a day.
`next_try_at` says when a slot is due again: one failure waits `FIRST_RETRY_SECS` (a day) and two or more wait `LATER_RETRY_SECS` (a week), both counted from the last, and a slot with no failures is due at once.
`miss_due` says whether that time has come; a mark is paced as a miss is.
`ui_first` sorts operations stably, so titles a user added in the UI come first, oldest entry first, and the rest keep their order.
`FetchPacer` is built once per job run with `load`, which reads the recorded misses and marks, and holds the run's remaining budget.
`load` also notes, for each title with a mark, the latest of its marks' next tries and the highest of their counts, so `admit` looks a title up once rather than reading every record.
`admit` refuses, without spending budget, a slot whose own record is not yet due and any slot of a title one of whose marks is not yet due.
The IMDB id is the title's, so while one episode's mark waits, every episode of the show waits with it.
`admit` also refuses any slot once the budget is spent.
Each refusal adds one to `deferred`.
A budget of 0 admits nothing.
`settle` takes the outcome of a search.
Every outcome is a search that started, so the title has an IMDB id: every mark of the slot's title ends, on whichever of its slots (`Store::clear_no_imdb_id`), and the title's misses stay.
Then `NoAcceptableRelease` records a miss for the slot, and `Acquired` or `Pending` clears the slot's record; `TemporarilyUnavailable` and `ProviderBusy` leave a miss as it is.
A search that did not run changes nothing.
`settle_no_imdb_id` records a mark for a try that found no IMDB id (`Store::record_no_imdb_id`), counting on from the title's marks.
The first mark of a title is logged at info, in DMM's words, with the slot and the days until TMDB is asked again; a later one at debug.
`settle` and `settle_no_imdb_id` keep the pacer's copy of the records and of each title's marks in step with the store, so a slot that missed is refused if the same run asks again, and a title whose marks a search ended is admitted again in the same run.
A failed store write is logged at warn with the slot and does not stop the job.
`tasks::reconcile_wanted` and `tasks::monitor_episodes` each load one pacer per run (see `tasks.md`).
A title's page can write a title's first mark before any run tries the title, the one the run's first try would write, when its record as TMDB gave it has no IMDB id or a check there finds none (`Store::record_first_no_imdb_id`, `ui.md`); the next run's pacer then refuses every slot of the title until the mark is due, as for a mark a run wrote.
