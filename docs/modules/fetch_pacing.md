# `fetch_pacing.rs`

Pacing for searches, so that one new title or a large setup cannot make the service search for thousands of episodes in one run.
`FetchMiss` holds how many times a slot's search found nothing and when it last did.
A slot is the string from `store::movie_slot` or `store::episode_slot`.
`Store` keeps one record per slot (see `store.md`).
`miss_due` says whether a slot may be searched again: one miss waits `FIRST_RETRY_SECS` (a day) and two or more wait `LATER_RETRY_SECS` (a week), both counted from the last miss.
A slot with no misses is always due.
`ui_first` sorts operations stably, so titles a user added in the UI come first, oldest entry first, and the rest keep their order.
`FetchPacer` is built once per job run with `load`, which reads the recorded misses, and holds the run's remaining budget.
`admit` refuses a slot whose miss is not yet due without spending budget, and refuses any slot once the budget is spent.
Each refusal adds one to `deferred`.
A budget of 0 admits nothing.
`settle` takes the outcome of a search.
`NoAcceptableRelease` records a miss, and `Acquired` or `Pending` clears the slot's record.
Any other outcome, including `TemporarilyUnavailable` and `ProviderBusy`, and a search that did not run, change nothing.
`settle` keeps the pacer's copy of the misses in step with the store, so a slot that missed is refused if the same run asks again.
A failed store write is logged at warn with the slot and does not stop the job.
`tasks::reconcile_wanted` and `tasks::monitor_episodes` each load one pacer per run (see `tasks.md`).
