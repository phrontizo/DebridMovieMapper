# `users.rs`

The record types for web UI accounts and sessions.
`Role` is `Admin` or `User`.
`UserRecord` holds a 16-character hex id, the name, the role, an optional Argon2id password hash, the optional Jellyfin user id and name, `created_at`, `tracking_since` (when watch tracking began for the user) and `credentials_version`.
Its `Debug` prints `password_hash` as `<redacted>` whether or not one is set.
`SessionRecord` holds the owning `user_id`, an `expires_at` time and the `credentials_version` the user had when the session was opened.
Both versions are `#[serde(default)]`, so a record from an earlier build reads as version 0.
`credentials_version` rises in the same write as each change of how the user signs in: a password set or cleared (`set_password`), and a Jellyfin link removed or moved to another account (`link_jellyfin`, `link_jellyfin_with_reading`, and `relink_by_name` on a move to another server).
A first link, a link to the account the user already has, a name refreshed and a role change leave it.
A session whose version is not its user's is no session (`ui.md`), so every session opened before such a change ends with it.
`Store` persists both (see `store.md`).

The functions `add_user`, `remove_user`, `set_password`, `set_role`, `link_jellyfin` and `link_jellyfin_with_reading` check the rules before they write.
They return a `UserError`; its `Store` variant carries only the store error's text.
Every one of them but `add_user`, and `refresh_jellyfin_name`, reads the user it changes through `find`, which reads the row with `Store::try_get_user`.
No row is `UserError::NotFound`.
A row that is there and cannot be read, because it does not decode or the read failed, is `UserError::Unreadable`, logged at warn with the user's id and no other field of the row, and nothing is written; it is not taken for a user who is gone.
`find` is `pub(crate)`: the list routes read through it the user an admin names (`ui.md`).
`set_role` gives back the role it replaced, read under the lock it sets the role under, so the users page tells a change from none without a read of its own.
A name is 1 to 40 characters after trimming and is unique without regard to case; the stored name keeps the case the admin typed.
A user needs a password (at least 8 characters) or a Jellyfin link, and a Jellyfin account links to one user, by its id and by its user name.
One user's name is never another user's Jellyfin user name, and a link's user name is never another user's name: sign-in looks a typed name up as a name first and as a Jellyfin user name second, so either would let one user take over the name another signs in with.
A user's own name may be their own Jellyfin user name.
`validate_new(existing, new)` holds these rules as a pure check of a `NewUser` against the users that exist, each given as its name and its link (Jellyfin id, user name), and returns the first `UserError` in `add_user`'s order: the name, a password or a link, the password length, then the name taken, the two name rules (`NameTaken`), and the link taken (`JellyfinAccountTaken`).
`add_user` calls it and then checks `AdminNeedsLocalPassword` itself, since that needs more than the names and links.
`link_jellyfin` calls it for the user as they would be with the new link, so the two name rules and the link rule hold when a link is added later; `link_jellyfin_with_reading` makes the same check.
First-start setup checks each user it adds to its draft with it (`setup.md`).
`link_jellyfin` sets `tracking_since` to the time of the link when it was unset, `link_jellyfin_with_reading` sets it to the time of every link it makes, and a new user created with a link starts tracking at creation.
At least one admin must keep a local password.
Removing or demoting the last such admin fails with `LastAdmin` when no other admin exists, and with `AdminNeedsLocalPassword` when other admins exist but none of them has a local password; clearing the last such admin's password fails with `AdminNeedsLocalPassword`.
The same error stops the first admin being created with only a Jellyfin link; a later admin may have only a link while another admin keeps a password.
Ids are 16 lowercase hex characters from 8 random bytes.
One lock serialises the changes, so two admin requests cannot interleave a check and a write.
`user_changes_guard()` returns that lock's guard to code elsewhere that must not interleave with a user change.
A list add in the UI holds it while it reads the user's watch state and writes the entry (`ui.md`), and a link judges the user's entries and writes its reading under it, so a link falls wholly before or wholly after an add.
No holder of the lock makes a Jellyfin request while it holds it.
`remove_user` wraps `Store::remove_user` and returns its `RemovalPreview`: the titles in the library that started leaving, and the listed ones the library does not hold, which are no longer fetched.
`refresh_jellyfin_name(store, id, link)` stores Jellyfin's current user name for the account a user is already linked to, since sign-in through Jellyfin looks the stored name up.
It holds the lock and makes the checks a link makes, so the new name may not be another user's name; it takes no reading, leaves `tracking_since` alone and ends no session.
It changes nothing for a user no longer linked to that account, or whose stored name already matches.
The users page calls it when an admin chooses the account the user already has (`ui.md`).

`reset_password_from_settings(store, name, password)` applies `RESET_PASSWORD_USER` and `RESET_PASSWORD` at start-up, after the store opens and before the UI answers (`main.md`): a way back from a lost admin password.
It looks `name` up as sign-in looks a typed name up (`auth::find_user`), and the user must be an admin.
It sets the password through `set_password`, so the length rule holds, the hash is made as any other and the credentials version rises, which ends that admin's sessions; it then removes their session rows.
Every outcome is logged at warn, and none stops the service.
A success logs "The password of admin {name} was set from RESET_PASSWORD. Remove RESET_PASSWORD_USER and RESET_PASSWORD from the environment and restart.", and does so at every start while the settings are there.
A name no user has logs "RESET_PASSWORD_USER does not name a user, so nobody's password was changed. Its value is not logged, in case it holds a password.", followed by "The admins are {names}." (sorted), or "There is no admin.".
A user who is not an admin logs "{name} is not an admin, and RESET_PASSWORD sets only an admin's password, so nothing was changed." with the admins' names.
A password under 8 characters logs that it has fewer than 8 characters and the password was not changed.
Before first-start setup is finished it logs that there are no users yet and no password was changed.
No line holds `RESET_PASSWORD` or the value of `RESET_PASSWORD_USER` as given: a line that names a user gives the stored name, so a password set in `RESET_PASSWORD_USER` by mistake does not reach the log (`config.md`).

`link_jellyfin_with_reading(store, jellyfin, id, link, now)` links a user to a Jellyfin account and takes that account's reading of their watch state as part of the link.
The reading is the truth: an entry on the user's list whose title it shows finished comes off as finished at the link, and starts leaving when nobody else lists it.
It works in this order:

1. It finds the user and makes the checks `link_jellyfin` makes for a link, holding no lock.
   When one fails, Jellyfin is not asked and nothing is written.
2. It reads `JellyfinClient::user_items` for the chosen account, holding no lock, so a slow Jellyfin holds up no other user change, list add or sync.
   A failed read returns `UserError::JellyfinUnreadable` and writes nothing.
3. It takes the lock and reads the user again.
   A user removed meanwhile is `UserError::NotFound`, one whose record can no longer be read is `UserError::Unreadable`, one whose record changed meanwhile is `UserError::ChangedMeanwhile`, and the checks of step 1 are made again; each writes nothing.
4. `jellyfin_sync::updates_for` turns the items into updates against the user's stored state of the titles they cover (`jellyfin_sync::stored_state_of`, which the sync uses too).
   The history keeps its real dates, except that a time at or after `now` is lowered to `now - 1`.
   A play with no date is stored with no time at all, unless the store already holds the item with the same played mark and position, which keeps its stored time.
   A play with no time counts as watched for an entry with no `counts_from`, never counts against a `counts_from`, and never counts as newly started.
   The reading is from the server the settings record names, and the user's stored state is first reckoned against it (`TitleWatch::reckon_against`, rule 44): state read from another server has every item marked as still to be written to this one, so the updates clear none of its marks (`TitleWatch::take_report`, rule 41), and `jellyfin_move::write_outstanding` writes them; state with no server recorded counts as in step with this one.
   A record that cannot be read returns `UserError::Store` and writes nothing.
5. Every entry of the user that has no `counts_from` and is not kept forever is judged against the state the user will have once the updates are applied (`finished_by_history`).
   A movie is finished when `watchlist::movie_finished` holds with no time, whenever the play was made, and a show when `watchlist::show_probably_finished` holds with the show's title record in the store; TMDB is not asked.
   A show the estimate cannot judge is left as it is, and the episode monitor's exact rule decides it at its next run.
   For a title the reading does not cover, the stored state is read with `Store::try_get_watch`, and when it cannot be read the link returns `UserError::Store` and writes nothing.
   Each finished entry leaves through a `ListChange::RemoveFinished` naming the entry as it was read.
   An entry with a `counts_from` is left to the normal rules, which count only the plays since then: it was made on purpose for a title already finished, kept at setup or added again in the UI to watch again.
6. One store transaction (`Store::commit_link`) writes the removals with their left records (reason "finished", at `now`) and leaving times, the watch state reckoned against the server, and the user record with the link and `tracking_since = now`.
   It writes only while the stored user record is the one read in step 3.
   A failed write returns `UserError::Store` and leaves all of them as they were.

The new `tracking_since` means nothing in the reading counts as the user starting a title, which also holds when a link replaces another.
No `counts_from` is set or moved.
It returns a `LinkReading` with the number of watch items it wrote, the number of entries that came off as finished (`finished`), and how many of those titles are in the library and started leaving because nobody else lists them (`leaving`).
The users page holds `AppState::jellyfin_gate` around a link (`ui.md`), so the account, the reading and the server it is reckoned against are of one server.

## A move to another Jellyfin server

`relink_by_name(store, jellyfin_users, now)` works out each user's Jellyfin link again for a move to another server (rule 37), `jellyfin_users` being the new server's accounts.
A user whose stored Jellyfin user name exactly one account answers to, compared as user names are, and whom no other user's name leads to that account, is linked to it under the name the new server gives it and tracked from `now`, as a link through the users page is.
Any other user who had a link, one with no user name stored included, is left unlinked for an admin to link on the users page, so two users never end up linked to one account (`a_move_links_each_user_again_by_their_jellyfin_user_name`, `a_move_never_links_two_users_to_one_account`).
When the link moved to another account id or went, the credentials version rises and the user's sessions end; a link made again to an account with the same id raises nothing, and a user with no link is not touched.
It returns a `Relinked` with the names in the service of those linked and those left unlinked, each sorted without regard to case, and the user records as the move writes them.
It reads the users and writes nothing: `jellyfin_move::move_to_server` writes the records in its one store transaction (`Store::begin_server_move`), holding the lock every user change holds.
A move is refused while an admin has no local password (rule 38), so no admin is left with neither a password nor a link; a user who is not an admin and has no password is left unable to sign in until linked again.
