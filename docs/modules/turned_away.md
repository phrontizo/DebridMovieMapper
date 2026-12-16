# `turned_away.rs`

The releases an admin turned away.
The rule numbers are those of the design `docs/superpowers/specs/2026-12-15-releases-behind-a-title-design.md`.
The store keeps them in its `turned_away` table, one row per release and scope, under the release's lowercased hash (`store.md`).
A row never expires; "Allow again" deletes it (rule 31).

## A row

A `TurnedAwayRow` holds the release's hash in lower case, its name when it was known, its `Scope`, the titles its page lists it under, the `Reason`, the admin's id and name, and the time.
`Scope::Everything` turns the release away for every title and episode it holds: a "Mark as bad" of a whole copy (rule 23), or "Never fetch this" on the release list (rule 27).
`Scope::Episode { show, season, episode }` turns it away for one episode of one show: a "Mark as bad" of one episode file (rule 23).
The key is `<hash>` for the first and `<hash>|<show>|<season>|<episode>` for the second, so one release can hold a row of each kind.
`titles` is read only by the title page: a whole-copy row records the titles the copy's record held when it was marked, or the title of the page "Never fetch this" was pressed on.
Refusal never reads it, so a whole-copy row refuses the release for every title.

`Reason` is shown and changes nothing else (rule 22).
`words` gives it as a page shows it: "Wrong language", "Poor picture", "Poor sound", "Wrong version or cut", "Something else", and "Turned away" for "Never fetch this".
`form_value` is the value the "Mark as bad" form sends for it, and `from_form` reads one back.
`from_form` reads only the five reasons the form offers, so a form cannot send "Turned away".

## Whether a release is refused

`Store::try_turned_away` reads every row into a `TurnedAway`: the rows by hash, and apart from them the hashes whose row does not decode (`unreadable`).
An unreadable hash is refused for everything, as a corrections row that does not decode is (`an_unreadable_row_refuses_its_hash_for_everything`).
A read that fails as a whole fails the call, and the reader then acts on nothing that needs the table.

`refuses(hash, kind, tmdb_id, episodes)` answers rule 29 for a title at hand: true when the release is turned away for everything, or, for a show, when it is turned away for any one of `episodes`.
A release turned away for one episode is still a copy of the others, and of no film (`a_release_turned_away_for_one_episode_is_refused_for_that_episode_only`).
`refuses_season(hash, show, season)` answers for a pack of one season: true when the release is turned away for everything or for any episode of that season, so consolidation does not fill a turned-away slot with the pack again.
`strip(copies)` takes what is turned away out of a list of copies.
It drops a copy whose release is turned away for everything, and takes from a show's copy the episodes its release is turned away for.
A copy left with no episode is dropped, since a show's copy with none reads as one whose coverage is unknown.
A show's copy whose coverage is unknown already is kept as it is (`strip_drops_a_whole_copy_and_the_turned_away_episodes_of_a_pack`).
`for_title(kind, tmdb_id)` gives the rows the title's page lists, newest first: each whole-copy row that names the title among its `titles`, and, for a show, each row of one of its episodes.
`of(hash)` gives a release's rows, and none for a hash whose row does not decode.
